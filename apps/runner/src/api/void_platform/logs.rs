//! `void project logs`: the app's merged log tail shaped as Void log
//! entries. Tenant logs are lines, not requests, so each line becomes one
//! entry on `/` — an honest approximation the CLI renders as a tail.
//!
//! Wire (stock `void` 1.17.1): `GET
//! /projects/:id/logs?since&limit&deploymentId&level` → `{data:
//! [{timestamp, outcome, logs: [{level, message[], timestamp}],
//! exceptions[], url, method, status}], runtimeLogs?}` (`--filter` is
//! client-side). `since` is a range (`15m`, `2h`, `3d`, default `1h`);
//! `level` is one of `error`, `warn`, `info`, `log`, `debug`, `all`.
//!
//! Level classification uses the persistent fleet journal's stored level
//! where present (and the body's embedded tracing/console prefix when a
//! journal row has none or the OTel ring is the only source). `--level
//! error` also surfaces edge 5xx responses from the access log and stored
//! error occurrences as Void log entries — a 5xx with no worker log and an
//! exception summary still match the CLI's error predicate. `runtimeLogs:
//! "minimal"` (instance setting `runtime_logs=minimal`) strips messages,
//! exception messages and URLs, keeping levels.
//!
//! Per-attempt attribution comes from the target rows, not the log lines
//! (which carry no deployment id): `deploymentId` resolves to one of this
//! project's target attempts, and only timestamped lines inside its serving
//! window are returned — from the attempt's creation to its close, or to
//! now for the currently serving attempt. The live in-memory tail has no
//! timestamps, so it only joins unfiltered reads and reads for the serving
//! attempt. An unknown-but-wellformed id reads as `{data: []}`: the same
//! shape as a known attempt with no logs, so the feed is not a project
//! oracle.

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
    deployment_target, models, service, AppState,
};

use super::{
    projects::app_scoped,
    remotedb::{parse_limit, since_ms},
    requests,
};

#[derive(Deserialize)]
pub(crate) struct LogsQuery {
    since: Option<String>,
    limit: Option<String>,
    #[serde(rename = "deploymentId")]
    deployment_id: Option<String>,
    level: Option<String>,
}

const LOG_LEVELS: &[&str] = &["error", "warn", "info", "log", "debug", "all"];

/// Drop leading ANSI CSI sequences for classification only; the stored body
/// keeps them verbatim.
fn skip_ansi_sequences(mut rest: &str) -> &str {
    while let Some(stripped) = rest.strip_prefix("\u{1b}[") {
        match stripped.find(|c: char| ('@'..='~').contains(&c)) {
            Some(end) => match stripped.get(end + 1..) {
                Some(tail) => rest = tail.trim_start(),
                None => break,
            },
            None => break,
        }
    }
    rest
}

/// The embedded level word of one line, mapped to Void's levels. Handles the
/// optional ISO timestamp, the tracing `LEVEL target: msg` shape, and the
/// `cell_console` console-method word (which overrides the tracing level),
/// mirroring `db::log_journal::classify_level`.
fn parse_prefix_level(body: &str) -> Option<&'static str> {
    let mut rest = skip_ansi_sequences(body.trim_start());
    let bytes = rest.as_bytes();
    if bytes.len() > 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[0..4].iter().all(u8::is_ascii_digit)
    {
        if let Some(end) = rest.find(char::is_whitespace) {
            rest = skip_ansi_sequences(rest[end..].trim_start());
        }
    }
    let map = |word: &str| match word {
        "ERROR" => "error",
        "WARN" => "warn",
        "INFO" => "info",
        "DEBUG" | "TRACE" => "debug",
        "LOG" => "log",
        _ => "log",
    };
    for word in ["TRACE", "DEBUG", "INFO", "WARN", "ERROR"] {
        let Some(after) = rest.strip_prefix(word) else {
            continue;
        };
        if !after.starts_with(char::is_whitespace) {
            continue;
        }
        let mut msg = after.trim_start();
        if let Some(idx) = msg.find(": ") {
            let (target, tail) = msg.split_at(idx);
            if !target.contains(char::is_whitespace) {
                msg = tail[2..].trim_start();
                if target == "cell_console" {
                    for console in ["ERROR", "WARN", "INFO", "LOG", "DEBUG"] {
                        if let Some(m) = msg.strip_prefix(console) {
                            if m.starts_with(char::is_whitespace) {
                                return Some(map(console));
                            }
                        }
                    }
                }
            }
        }
        return Some(map(word));
    }
    None
}

/// One line's Void level. A structured journal row already knows error/warn
/// (its `level` column); an explicit info/debug/log prefix still refines
/// the catch-all, and plain unprefixed lines stay `log` (the historical
/// Void rendering for plain console output).
fn classify_level(body: &str, stored: Option<&str>) -> &'static str {
    // The journal's stored `info` is a catch-all (INFO/TRACE/DEBUG/console
    // LOG/plain — see `db::log_journal::classify_level`), so only error/warn
    // are trusted from the column; everything else parses the embedded
    // prefix, matching the OTel/tail path and keeping Void's debug/log levels.
    match stored {
        Some("error") => return "error",
        Some("warn") => return "warn",
        _ => {}
    }
    parse_prefix_level(body).unwrap_or("log")
}

/// One tenant log line as a Void log entry on `/`: the CLI renders each
/// entry's `logs` block under its method/url/status line.
fn entry_for_line(line: &str, timestamp_ms: i64, level: &str, minimal: bool) -> serde_json::Value {
    let message: Vec<&str> = if minimal { Vec::new() } else { vec![line] };
    json!({
        "timestamp": timestamp_ms,
        "outcome": "ok",
        "logs": [{ "level": level, "message": message, "timestamp": timestamp_ms }],
        "exceptions": [],
        "url": if minimal { "" } else { "/" },
        "method": "-",
        "status": "-",
    })
}

fn edge_entry(record: &requests::AccessRecord, minimal: bool) -> serde_json::Value {
    json!({
        "timestamp": record.ts_ms,
        "outcome": "ok",
        "logs": [],
        "exceptions": [],
        "url": if minimal {
            ""
        } else {
            record.path.as_deref().unwrap_or("/")
        },
        "method": record.method,
        "status": record.status.to_string(),
    })
}

fn exception_entry(
    ts_us: i64,
    kind: &str,
    message: &str,
    method: &str,
    path: &str,
    http_status: i64,
    minimal: bool,
) -> serde_json::Value {
    let ts_ms = ts_us / 1000;
    let status = if http_status > 0 {
        http_status.to_string()
    } else {
        "-".to_string()
    };
    json!({
        "timestamp": ts_ms,
        "outcome": "exception",
        "logs": [],
        "exceptions": [{
            "name": kind,
            "message": if minimal { "" } else { message },
            "timestamp": ts_ms,
        }],
        "url": if minimal {
            ""
        } else if path.is_empty() {
            "/"
        } else {
            path
        },
        "method": if method.is_empty() { "-" } else { method },
        "status": status,
    })
}

/// Mirrors the CLI's `filterLogEntries` level predicate, so server-side
/// filtering never disagrees with the client's own filter.
fn entry_matches_level(entry: &serde_json::Value, level: &str) -> bool {
    if level == "all" {
        return true;
    }
    if level == "error" {
        if entry.get("outcome").and_then(|v| v.as_str()) != Some("ok") {
            return true;
        }
        if entry
            .get("exceptions")
            .and_then(|v| v.as_array())
            .is_some_and(|ex| !ex.is_empty())
        {
            return true;
        }
        if entry
            .get("status")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<i64>().ok())
            .is_some_and(|s| s >= 500)
        {
            return true;
        }
        return entry
            .get("logs")
            .and_then(|v| v.as_array())
            .is_some_and(|logs| {
                logs.iter()
                    .any(|l| l.get("level").and_then(|v| v.as_str()) == Some("error"))
            });
    }
    entry
        .get("logs")
        .and_then(|v| v.as_array())
        .is_some_and(|logs| {
            logs.iter()
                .any(|l| l.get("level").and_then(|v| v.as_str()) == Some(level))
        })
}

/// Structured persistent journal rows for one scope/window: `(ts_us, level,
/// body)`. Empty when the journal has nothing (older installs / OTel-only
/// captures), in which case the caller falls back to the OTel ring.
async fn journal_rows(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    environment_id: &str,
    start_ms: i64,
    end_ms: i64,
) -> Vec<(i64, String, String)> {
    let start_us = start_ms.max(0).saturating_mul(1000);
    let end_us = end_ms.max(0).saturating_mul(1000);
    sqlx::query_as::<_, (i64, String, String)>(
        "SELECT ts_us, level, body FROM metrics.app_log_journal \
         WHERE app_id = ? AND environment_id = ? AND ts_us >= ? AND ts_us <= ? \
         ORDER BY ts_us ASC LIMIT 2000",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(start_us)
    .bind(end_us)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

/// Stored error occurrences for one scope/window, used to surface exception
/// summaries in the `error` filter.
async fn exception_rows(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    environment_id: &str,
    start_ms: i64,
    end_ms: i64,
    limit: i64,
) -> Vec<(i64, String, String, String, String, String, i64)> {
    let start_us = start_ms.max(0).saturating_mul(1000);
    let end_us = end_ms.max(0).saturating_mul(1000);
    sqlx::query_as::<_, (i64, String, String, String, String, String, i64)>(
        "SELECT ts_us, trace_id, kind, message, method, path, http_status \
         FROM metrics.app_error_event \
         WHERE app_id = ? AND environment_id = ? AND ts_us >= ? AND ts_us <= ? \
         ORDER BY ts_us DESC LIMIT ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(start_us)
    .bind(end_us)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

/// What a `deploymentId` resolved to: its serving window plus whether its
/// target is a preview (and then its environment, when its storage still
/// exists). `None` reads as "no such attempt in this project" — unknown
/// renders as empty, never as an error.
struct AttemptScope {
    start_ms: i64,
    end_ms: Option<i64>,
    preview: bool,
    env: Option<models::Environment>,
}

/// Resolve a `deploymentId` to its serving window: `(start_ms, None)` for
/// the currently serving attempt (it owns everything since its creation),
/// `(start_ms, Some(end_ms))` for a closed one. Malformed ids fail closed
/// with a 400, mirroring the platform's `invalid deploymentId format`.
#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
async fn attempt_window(
    pool: &sqlx::SqlitePool,
    app: &models::App,
    deployment_id: &str,
) -> Result<Option<AttemptScope>, axum::response::Response> {
    if uuid::Uuid::parse_str(deployment_id.trim()).is_err() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid deploymentId format"})),
        )
            .into_response());
    }
    let id = deployment_id.trim();
    let attempt = deployment_target::store::get_deployment(pool, id)
        .await
        .unwrap_or(None);
    let Some(attempt) = attempt else {
        return Ok(None);
    };
    let target = deployment_target::store::get_target(pool, &attempt.target_id)
        .await
        .unwrap_or(None);
    let Some(target) = target else {
        return Ok(None);
    };
    if target.app_id != app.id {
        return Ok(None);
    }
    let Some(start) = models::parse_time(&attempt.created_at).map(|t| t.timestamp_millis()) else {
        return Ok(None);
    };
    // A closed attempt owns its own lifetime; the serving attempt is still
    // open. Interleaved generations are rare and the window is an
    // attribution aid, not a guarantee.
    let serving: Option<(Option<String>,)> =
        sqlx::query_as("SELECT serving_deployment_id FROM deployment_target WHERE id = ?")
            .bind(&attempt.target_id)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
    // A preview attempt reads the preview's own telemetry below — never
    // production's. A preview whose storage is already gone resolves with
    // no environment, which the handler renders as empty with its marker.
    let preview = target.kind == deployment_target::TargetKind::Preview;
    let env = if preview {
        crate::db::get_environment_by_ref(pool, &app.id, &target.source_ref)
            .await
            .unwrap_or(None)
    } else {
        None
    };
    if serving.as_ref().and_then(|(sid,)| sid.as_deref()) == Some(id) {
        return Ok(Some(AttemptScope {
            start_ms: start,
            end_ms: None,
            preview,
            env,
        }));
    }
    let end = models::parse_time(&attempt.updated_at)
        .map(|t| t.timestamp_millis())
        .unwrap_or(start);
    Ok(Some(AttemptScope {
        start_ms: start,
        end_ms: Some(end),
        preview,
        env,
    }))
}

pub async fn logs_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let Some(range_ms) = since_ms(query.since.as_deref()) else {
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
    let level = query.level.as_deref().unwrap_or("all");
    if !LOG_LEVELS.contains(&level) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid level parameter, must be one of: error, warn, info, log, debug, all"})),
        )
            .into_response();
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    let cutoff_ms = now_ms - range_ms;
    // A deployment filter narrows the read to the attempt's window; the
    // unfiltered read keeps the old merged-tail behavior with `since`
    // applied to the timestamped rows.
    let attempt = match query.deployment_id.as_deref() {
        Some(deployment_id) => match attempt_window(&state.pool, &app, deployment_id).await {
            Ok(attempt) => attempt,
            Err(res) => return res,
        },
        None => None,
    };
    if query.deployment_id.is_some() && attempt.is_none() {
        return (StatusCode::OK, Json(json!({ "data": [] }))).into_response();
    }
    // A preview attempt reads the preview's own telemetry and fleet tail —
    // never production's. A preview whose storage is already gone has no
    // rows to read: empty with its marker, like the unknown id above.
    let preview_tail_key;
    let (window_start, window_end, tail_key, target_marker) = match &attempt {
        Some(scope) => {
            let marker = if scope.preview {
                "preview"
            } else {
                "production"
            };
            let key = match scope.env.as_ref() {
                Some(env) if scope.preview => {
                    preview_tail_key =
                        crate::fleet::supervisor::env_fleet_key(&app.slug, &env.label);
                    preview_tail_key.as_str()
                }
                _ => &app.slug,
            };
            (
                scope.start_ms,
                scope.end_ms.unwrap_or(now_ms),
                key,
                Some(marker),
            )
        }
        None => (cutoff_ms, now_ms, app.slug.as_str(), None),
    };
    let serving = match &attempt {
        Some(scope) => scope.end_ms.is_none(),
        None => true,
    };
    let deployment = match (&query.deployment_id, target_marker) {
        (Some(id), Some(target)) => Some(json!({"id": id.trim(), "target": target})),
        _ => None,
    };
    let start_ms = window_start.max(cutoff_ms);
    let minimal = requests::runtime_logs_minimal(&state.pool).await;
    let mut entries: Vec<(i64, serde_json::Value)> = Vec::new();
    let environment_id = attempt
        .as_ref()
        .and_then(|scope| scope.env.as_ref())
        .map(|env| env.id.clone());
    let env_id_for_scope = environment_id.clone().unwrap_or_default();
    // A preview with no storage left reads nothing (but keeps its marker);
    // every other filtered read addresses its own target's telemetry.
    let readable = !matches!(&attempt, Some(scope) if scope.preview && scope.env.is_none());
    if readable {
        let journal = journal_rows(
            &state.pool,
            &app.id,
            &env_id_for_scope,
            start_ms,
            window_end,
        )
        .await;
        // Multiset budgets keep genuinely repeated lines while subtracting
        // the same event captured by more than one store.
        let mut journal_bodies: HashMap<String, usize> = HashMap::new();
        let mut journal_keys: HashMap<(i64, String), usize> = HashMap::new();
        for (ts_us, _stored_level, body) in &journal {
            let ts_ms = ts_us / 1000;
            if ts_ms < start_ms || ts_ms > window_end {
                continue;
            }
            journal_keys
                .entry((ts_ms, body.clone()))
                .and_modify(|n| *n += 1)
                .or_insert(1);
        }
        for (ts_us, stored_level, body) in journal {
            let ts_ms = ts_us / 1000;
            if ts_ms < start_ms || ts_ms > window_end {
                continue;
            }
            *journal_bodies.entry(body.clone()).or_insert(0) += 1;
            let level = classify_level(&body, Some(&stored_level));
            entries.push((ts_ms, entry_for_line(&body, ts_ms, level, minimal)));
        }
        // The OTel ring is a separate ingest path: merge it with the journal,
        // subtracting occurrences already present at the same (ts, body).
        if let Ok(scope) =
            service::observe::telemetry_scope(&state.pool, &app.id, environment_id.as_deref()).await
        {
            let since_us = start_ms.max(0).saturating_mul(1000);
            if let Ok(rows) = crate::db::list_app_logs(
                &state.pool,
                &scope.app_id,
                &scope.environment_id,
                since_us,
                2000,
            )
            .await
            {
                let mut matched_otel: HashMap<(i64, String), usize> = HashMap::new();
                for (ts_us, body) in rows {
                    let ts_ms = ts_us / 1000;
                    if ts_ms < start_ms || ts_ms > window_end {
                        continue;
                    }
                    let key = (ts_ms, body.clone());
                    let journal_count = journal_keys.get(&key).copied().unwrap_or(0);
                    let matched = matched_otel.entry(key).or_insert(0);
                    if *matched < journal_count {
                        *matched += 1;
                        continue;
                    }
                    *matched += 1;
                    let level = classify_level(&body, None);
                    entries.push((ts_ms, entry_for_line(&body, ts_ms, level, minimal)));
                }
            }
        }
        // The live in-memory tail has no timestamps: it joins only reads where
        // "now" belongs — the unfiltered tail and the serving attempt's — and
        // skips lines the persistent journal already returned (same fleet
        // pipe feeds both; only the writer's short batch lag can diverge).
        if serving {
            let tail =
                crate::telemetry::logs::tail(&state.logs, tail_key, limit as usize * 2).await;
            for line in tail {
                if let Some(remaining) = journal_bodies.get_mut(&line) {
                    if *remaining > 0 {
                        *remaining -= 1;
                        continue;
                    }
                }
                let level = classify_level(&line, None);
                entries.push((now_ms, entry_for_line(&line, now_ms, level, minimal)));
            }
        }
        // Error-filter summaries: edge 5xx responses and stored exception
        // occurrences that the worker's log lines alone would miss.
        if level == "error" {
            let errors = exception_rows(
                &state.pool,
                &app.id,
                &env_id_for_scope,
                start_ms,
                window_end,
                limit,
            )
            .await;
            // Collapse framework/logged copies of one throw (same non-empty
            // trace id).
            let mut kept_exceptions: Vec<(i64, String, String, String, String, i64)> = Vec::new();
            let mut seen_traces: HashSet<(String, String, String, i64)> = HashSet::new();
            for (ts_us, trace_id, kind, message, method, path, http_status) in errors {
                if !trace_id.is_empty() {
                    let norm_path = if path.is_empty() {
                        "/".to_string()
                    } else {
                        path.clone()
                    };
                    let trace_key = (trace_id, method.clone(), norm_path, http_status);
                    if !seen_traces.insert(trace_key) {
                        continue;
                    }
                }
                kept_exceptions.push((ts_us, kind, message, method, path, http_status));
            }
            let ownership = requests::owned_hosts(&state, &app).await;
            let bytes = requests::read_access_log(&state.config).await;
            let env_scope = attempt
                .as_ref()
                .filter(|scope| scope.preview)
                .and_then(|scope| scope.env.as_ref());
            let mut owned_edges: Vec<requests::AccessRecord> = Vec::new();
            for line in requests::tail_lines(&bytes) {
                let Some(record) = requests::parse_access_record(line) else {
                    continue;
                };
                if record.ts_ms < start_ms || record.ts_ms > window_end || record.status < 500 {
                    continue;
                }
                let owned = match env_scope {
                    Some(env) => ownership.owns_env(&record.host, &env.id, &env.label),
                    None => ownership.owns_production(&record.host),
                };
                if owned {
                    owned_edges.push(record);
                }
            }
            // Multiset-count suppression: each kept exception covers at most
            // one same-(method,path,status) edge hit, the nearest in time;
            // later distinct hits stay visible as bare edge entries.
            let mut consumed_edges = vec![false; owned_edges.len()];
            for (ts_us, _, _, method, path, http_status) in &kept_exceptions {
                if *http_status <= 0 || method.is_empty() || path.is_empty() {
                    continue;
                }
                let norm_path = path.clone();
                let exc_ms = ts_us / 1000;
                let mut best: Option<(usize, i64)> = None;
                for (idx, edge) in owned_edges.iter().enumerate() {
                    if consumed_edges[idx] || edge.method != *method || edge.status != *http_status
                    {
                        continue;
                    }
                    let edge_path = edge.path.as_deref().unwrap_or("/");
                    if edge_path != norm_path {
                        continue;
                    }
                    let delta = (edge.ts_ms - exc_ms).abs();
                    if best.is_none_or(|(_, best_delta)| delta < best_delta) {
                        best = Some((idx, delta));
                    }
                }
                if let Some((idx, _)) = best {
                    consumed_edges[idx] = true;
                }
            }
            for (idx, edge) in owned_edges.iter().enumerate() {
                if !consumed_edges[idx] {
                    entries.push((edge.ts_ms, edge_entry(edge, minimal)));
                }
            }
            for (ts_us, kind, message, method, path, http_status) in &kept_exceptions {
                entries.push((
                    ts_us / 1000,
                    exception_entry(*ts_us, kind, message, method, path, *http_status, minimal),
                ));
            }
        }
    }
    // Server-side level filter mirrors the CLI's own predicate so sparse
    // matching rows are not hidden by the newest-N limit.
    if level != "all" {
        entries.retain(|(_, entry)| entry_matches_level(entry, level));
    }
    // Oldest first; the newest `limit` wins when the window overflows.
    entries.sort_by_key(|(ts, _)| *ts);
    if entries.len() > limit as usize {
        entries.drain(..entries.len() - limit as usize);
    }
    let data: Vec<serde_json::Value> = entries.into_iter().map(|(_, entry)| entry).collect();
    let mut body = json!({ "data": data });
    if minimal {
        body["runtimeLogs"] = json!("minimal");
    }
    if let Some(deployment) = deployment {
        body["deployment"] = deployment;
    }
    (StatusCode::OK, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_structured_and_prefixed_levels() {
        assert_eq!(
            classify_level("ERROR cello::x: boom", Some("error")),
            "error"
        );
        assert_eq!(
            classify_level("2026-01-01T00:00:00.000Z WARN cello::x: careful", None),
            "warn"
        );
        assert_eq!(
            classify_level("INFO cell_console: ERROR SyntaxError: x", None),
            "error"
        );
        assert_eq!(
            classify_level("INFO cell_console: WARN careful", None),
            "warn"
        );
        assert_eq!(classify_level("INFO cello::x: hello", None), "info");
        assert_eq!(classify_level("INFO cell_console: LOG hello", None), "log");
        assert_eq!(
            classify_level("INFO cell_console: DEBUG hello", None),
            "debug"
        );
        assert_eq!(classify_level("DEBUG cello::x: dbg", None), "debug");
        assert_eq!(classify_level("TRACE cello::x: trc", None), "debug");
        assert_eq!(classify_level("plain error happened", None), "log");
        assert_eq!(
            classify_level("\u{1b}[31mERROR cello::x: boom", None),
            "error"
        );
        // Stored `info` is a catch-all: fall through to the prefix parser so
        // journal lines keep debug/log classification and match OTel/tail.
        assert_eq!(classify_level("hello", Some("info")), "log");
        assert_eq!(classify_level("INFO cello::x: hello", Some("info")), "info");
        assert_eq!(classify_level("DEBUG cello::x: dbg", Some("info")), "debug");
        assert_eq!(
            classify_level("INFO cell_console: LOG hello", Some("info")),
            "log"
        );
        assert_eq!(classify_level("hello", Some("warn")), "warn");
        assert_eq!(classify_level("hello", Some("error")), "error");
    }

    #[test]
    fn level_filter_matches_cli_predicate() {
        let error_entry = entry_for_line("ERROR boom", 1, "error", false);
        let warn_entry = entry_for_line("WARN careful", 1, "warn", false);
        let plain_entry = entry_for_line("hello", 1, "log", false);
        let edge_5xx = json!({
            "timestamp": 1, "outcome": "ok", "logs": [], "exceptions": [],
            "url": "/", "method": "GET", "status": "502",
        });
        let exception = exception_entry(1000, "TypeError", "bad", "GET", "/x", 0, false);
        assert!(entry_matches_level(&error_entry, "error"));
        assert!(entry_matches_level(&edge_5xx, "error"));
        assert!(entry_matches_level(&exception, "error"));
        assert!(!entry_matches_level(&warn_entry, "error"));
        assert!(!entry_matches_level(&plain_entry, "error"));
        assert!(entry_matches_level(&warn_entry, "warn"));
        assert!(!entry_matches_level(&error_entry, "warn"));
        assert!(entry_matches_level(&plain_entry, "log"));
        assert!(!entry_matches_level(&warn_entry, "log"));
        assert!(entry_matches_level(&plain_entry, "all"));
    }

    #[test]
    fn minimal_entries_keep_levels_but_hide_messages_and_urls() {
        let entry = entry_for_line("ERROR boom", 1, "error", true);
        assert_eq!(entry["logs"][0]["level"], "error");
        assert_eq!(entry["logs"][0]["message"], json!([]));
        assert_eq!(entry["url"], "");
        let ex = exception_entry(1000, "TypeError", "bad", "GET", "/x", 500, true);
        assert_eq!(ex["exceptions"][0]["name"], "TypeError");
        assert_eq!(ex["exceptions"][0]["message"], "");
        assert_eq!(ex["url"], "");
        assert_eq!(ex["status"], "500");
    }
}
