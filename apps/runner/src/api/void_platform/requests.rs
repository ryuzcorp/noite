//! `GET /projects/:id/requests`: the project's edge request feed for
//! `void project requests [--status 5xx] [--range]`.
//!
//! Wire (stock `void` 1.13.1): `GET /projects/:id/requests?since&limit&status`
//! → `{data: [{timestamp, type, method, status, bytes, durationMs}]}`,
//! oldest first. `since` is a range (`15m`, `2h`, `3d`, default `1h`);
//! `status` is `all` (or absent), a class (`5xx`) or an exact code
//!
//! The source is the runner's own Caddy access log — the same file the
//! metrics ingest tails — read per request and attributed by Host to this
//! app's tenant, legacy environment, and canonical flat preview hosts.
//! Edge-generated responses count:
//! unlike the metrics counters (which only fold lines the fleet's
//! `reverse_proxy` answered), this feed includes gate refusals, edge 429s
//! and error pages, which is exactly the CLI's contract (edge-generated 5xx
//! included). A flat host is attributed only when it is exactly the hostname
//! computed from this app's own environment rows and no tenant slug or
//! verified custom domain owns it (the edge serves that owner there), so a
//! sibling project's host never leaks in. Custom domains are not attributed
//! yet: traffic on a verified custom hostname reads as no requests rather
//! than another app's.
//!
//! Bounded: the read takes the file's last megabyte, skips unparseable
//! lines, caps scanned lines, and clamps `limit` into `1..=1000`. A missing
//! or unreadable access log reads as no requests, never a 500 — the edge
//! may legitimately have no log in some installs.

use std::collections::HashSet;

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
    host::edge::{normalize_edge_host, parse_edge_slug, parse_env_host},
    host::preview_auth::{flat_host_shadowed, unique_flat_hosts, FlatHostEnv},
    AppState,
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

#[derive(Deserialize)]
pub(crate) struct RequestsQuery {
    since: Option<String>,
    limit: Option<String>,
    status: Option<String>,
}

struct StatusFilter {
    /// `None` reads as unfiltered (`all` or absent); `Some(class)` matches
    /// the status class digit, `Some(exact)` the full code.
    class: Option<char>,
    exact: Option<String>,
}

fn parse_status_filter(raw: Option<&str>) -> Result<StatusFilter, String> {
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

/// One Caddy access-log line attributed to this app, or `None` for another
/// host, an unparseable line, or a line missing the fields the entry needs.
fn parse_request_line(
    line: &str,
    app_slug: &str,
    tenant_bases: &[String],
    flat_hosts: &HashSet<String>,
    cutoff_ms: i64,
    filter: &StatusFilter,
) -> Option<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let host = value
        .pointer("/request/host")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // One normalization for every shape, as the Go edge applies before it
    // matches a Host: a dotted tenant host must not miss its route and be
    // read as another app's (or a flat preview's) line, while a malformed
    // authority (leading dot, repeated terminal dots, extra colon,
    // whitespace) names no served route and is skipped.
    let host = normalize_edge_host(host)?;
    let host = host.as_str();
    // This app's tenant host, one of its legacy environment hosts
    // (`<label>.<slug>.<base>`), or one of the canonical flat preview hosts
    // computed from its own environment rows; anything else belongs to
    // another app and is skipped. A flat host is a single label, so the slug
    // parser already claims its shape: the exact set decides, never a prefix.
    let ours = flat_hosts.contains(host)
        || match parse_edge_slug(host, tenant_bases) {
            Some(slug) => slug == app_slug,
            None => match parse_env_host(host, tenant_bases) {
                Some((slug, _)) => slug == app_slug,
                None => false,
            },
        };
    if !ours {
        return None;
    }
    let ts = value.pointer("/ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if ts <= 0.0 {
        return None;
    }
    let ts_ms = (ts * 1000.0).round() as i64;
    if ts_ms < cutoff_ms {
        return None;
    }
    let status = value
        .pointer("/status")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if status <= 0 {
        return None;
    }
    let status_text = status.to_string();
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
    let timestamp = chrono::DateTime::from_timestamp_millis(ts_ms)
        .map(|ts| ts.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default();
    Some(json!({
        "timestamp": timestamp,
        // The platform classifies request kinds server-side; the runner has
        // no equivalent taxonomy, so every line reads as a plain request.
        "type": "request",
        "method": method,
        "status": status_text,
        "bytes": bytes,
        "durationMs": duration_ms,
    }))
}

/// The selected app's own canonical flat preview hosts, normalized. Ownership
/// comes from the whole routed inventory (every environment row, parked ones
/// included): a hostname another row renders — a same-ref duplicate, or two
/// projects whose slug prefix and 32-bit hash coincide — is ambiguous and
/// excluded, so neither project can select the same log lines. A host a
/// tenant slug or verified custom domain owns is excluded the same way the
/// edge gives it precedence (`flat_host_shadowed`); a generated flat host can
/// never spell a platform host because it always carries the `-p-<hash8>`
/// seam. One environment-route read plus one shadow check per owned host per
/// read; the log lines are filtered against this set in a single pass.
async fn owned_flat_hosts(state: &AppState, app_id: &str, bases: &[String]) -> HashSet<String> {
    let Ok(envs) = db::list_environment_routes(&state.pool).await else {
        return HashSet::new();
    };
    let rows: Vec<FlatHostEnv<'_>> = envs
        .iter()
        .map(|env| FlatHostEnv {
            slug: &env.app_slug,
            app_id: &env.app_id,
            environment_id: &env.id,
            git_ref: &env.git_ref,
        })
        .collect();
    let mut owned = HashSet::new();
    for (host, (owner, _environment)) in unique_flat_hosts(&rows, bases) {
        if owner != app_id {
            continue;
        }
        // A read failure fails closed: an unattributed flat host reads as no
        // requests, never as another owner's traffic.
        if flat_host_shadowed(&state.pool, bases, &host)
            .await
            .unwrap_or(true)
        {
            continue;
        }
        // `unique_flat_hosts` renders the canonical lowercase hostname, so
        // it is already the key `parse_request_line` normalizes to.
        owned.insert(host);
    }
    owned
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
    let tenant_bases = state.config.tenant_bases();
    let flat_hosts = owned_flat_hosts(&state, &app.id, &tenant_bases).await;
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
    let cutoff_ms = chrono::Utc::now().timestamp_millis() - range_ms;
    let path = crate::host::accesslog::access_log_path(&state.config);
    // The log is a plain file append; blocking I/O stays off the async
    // workers, and only the tail is ever buffered.
    let bytes = tokio::task::spawn_blocking(move || -> Vec<u8> {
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
    .unwrap_or_default();
    // A missing or unreadable log reads as no requests: the edge may have
    // no log in some installs, and that is not a request failure.
    if bytes.is_empty() {
        return (StatusCode::OK, Json(json!({"data": []}))).into_response();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut entries = Vec::new();
    // Chronological file, oldest first: skip a leading partial line (the
    // tail cut lands mid-line), then filter in one pass.
    let mut lines = text.lines();
    if (bytes.len() as u64) >= TAIL_BYTES && !text.starts_with('{') {
        lines.next();
    }
    for line in lines.take(MAX_SCANNED_LINES) {
        if let Some(entry) = parse_request_line(
            line,
            &app.slug,
            &tenant_bases,
            &flat_hosts,
            cutoff_ms,
            &filter,
        ) {
            entries.push(entry);
        }
    }
    // Newest `limit`, oldest first — the platform's DESC-then-reverse.
    if entries.len() > limit as usize {
        entries.drain(..entries.len() - limit as usize);
    }
    (StatusCode::OK, Json(json!({"data": entries}))).into_response()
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
            "request": {"host": host, "method": "GET", "uri": "/x?q=1"},
        })
        .to_string()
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
        let entry = parse_request_line(
            &line("my-app.localhost", 502, 1_800_000_000.0),
            "my-app",
            &bases,
            &HashSet::new(),
            0,
            &StatusFilter {
                class: Some('5'),
                exact: None,
            },
        )
        .expect("tenant 5xx passes the class filter");
        assert_eq!(entry["method"], "GET");
        assert_eq!(entry["status"], "502");
        assert_eq!(entry["type"], "request");
        // The edge normalizes a trailing dot before matching, so the same
        // dotted tenant host belongs to this app (and a port changes nothing).
        for host in ["my-app.localhost.", "my-app.localhost.:9443"] {
            assert!(
                parse_request_line(
                    &line(host, 200, 1_800_000_000.0),
                    "my-app",
                    &bases,
                    &HashSet::new(),
                    0,
                    &no_filter(),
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
                parse_request_line(
                    &line(host, 200, 1_800_000_000.0),
                    "my-app",
                    &bases,
                    &HashSet::new(),
                    0,
                    &no_filter(),
                )
                .is_none(),
                "malformed authority never attributes: {host:?}"
            );
        }
        // Another app's host never attributes.
        assert!(parse_request_line(
            &line("other.localhost", 502, 1_800_000_000.0),
            "my-app",
            &bases,
            &HashSet::new(),
            0,
            &no_filter(),
        )
        .is_none());
        // The class filter drops non-matching statuses.
        assert!(parse_request_line(
            &line("my-app.localhost", 200, 1_800_000_000.0),
            "my-app",
            &bases,
            &HashSet::new(),
            0,
            &StatusFilter {
                class: Some('5'),
                exact: None,
            },
        )
        .is_none());
    }

    #[test]
    fn env_host_attributes_to_the_app() {
        let bases = vec!["localhost".to_string()];
        assert!(parse_request_line(
            &line("preview.my-app.localhost", 200, 1_800_000_000.0),
            "my-app",
            &bases,
            &HashSet::new(),
            0,
            &no_filter(),
        )
        .is_some());
    }

    #[test]
    fn flat_host_attributes_only_when_it_is_this_apps_own() {
        let bases = vec!["localhost".to_string()];
        let base = bases.first().expect("base");
        let own = crate::host::preview_auth::flat_preview_hostname(
            "my-app",
            "app-1",
            "refs/heads/feat-x",
            base,
        );
        let sibling = crate::host::preview_auth::flat_preview_hostname(
            "other",
            "app-2",
            "refs/heads/feat-x",
            base,
        );
        let unknown = crate::host::preview_auth::flat_preview_hostname(
            "my-app",
            "app-1",
            "refs/heads/nope",
            base,
        );
        let own_set = HashSet::from([own.clone()]);
        // The exact canonical host is this app's, with or without a port.
        for host in [own.clone(), format!("{own}:9443")] {
            assert!(
                parse_request_line(
                    &line(&host, 200, 1_800_000_000.0),
                    "my-app",
                    &bases,
                    &own_set,
                    0,
                    &no_filter(),
                )
                .is_some(),
                "own flat host attributes: {host}"
            );
        }
        for host in [&sibling, &unknown] {
            assert!(
                parse_request_line(
                    &line(host, 200, 1_800_000_000.0),
                    "my-app",
                    &bases,
                    &own_set,
                    0,
                    &no_filter(),
                )
                .is_none(),
                "a sibling or unknown flat host never attributes: {host}"
            );
        }
        // A sibling project's read never sees this app's host either.
        let sibling_set = HashSet::from([sibling.clone()]);
        assert!(parse_request_line(
            &line(&own, 200, 1_800_000_000.0),
            "other",
            &bases,
            &sibling_set,
            0,
            &no_filter(),
        )
        .is_none());
    }

    #[test]
    fn a_shadowed_flat_host_is_not_this_apps() {
        // The set `owned_flat_hosts` builds leaves out a host a tenant slug
        // or verified custom domain owns; the parser must then skip it even
        // though it is the canonical hostname for our own environment row.
        let bases = vec!["localhost".to_string()];
        let base = bases.first().expect("base");
        let shadowed = crate::host::preview_auth::flat_preview_hostname(
            "my-app",
            "app-1",
            "refs/heads/feat-x",
            base,
        );
        assert!(parse_request_line(
            &line(&shadowed, 200, 1_800_000_000.0),
            "my-app",
            &bases,
            &HashSet::new(),
            0,
            &no_filter(),
        )
        .is_none());
    }
}
