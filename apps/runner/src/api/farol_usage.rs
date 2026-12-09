//! `GET /v2/usage`: the service-plane metering feed (stack spec §4.7).
//!
//! Cursor-paged, at-least-once records `{project, kind, window, value}` for
//! per-project metering. Outer bills and alerts from it. Callers need
//! `instance:usage` (or `instance:admin`); the read itself is audited
//! (`usage.read`).
//!
//! Kinds and windows:
//!
//! - `requests`: exact per-minute counts from `edge_minute` (the edge's
//!   exact counters, persisted by the runner). Window is the UTC minute.
//! - `build_ms`: one record per terminal deploy **and** per terminal
//!   non-serving build check (`POST .../builds`), the wall time from row
//!   creation to close. Window is the completion minute. Every terminal
//!   status counts (success, failed, cancelled, stalled, stale): machine
//!   time is consumed whatever the outcome.
//! - `cpu_ms`: milliseconds of fleet CPU per project-hour, summed over the
//!   project's environments from the hourly rollups.
//! - `memory_bytes`: peak fleet memory per project-hour (the max of the
//!   hourly peaks across environments).
//! - `log_bytes`: ingested log bytes per project-hour, summed over the
//!   project's environments.
//! - `durable_bytes` / `r2_bytes`: storage gauges for the current hour, measured
//!   from the bucket at read time: `r2/` prefix bytes are R2 objects, all
//!   other bytes under the fleet prefix are D1 durability plus co-located
//!   engine state (there is no separate DO kind). A storage kind that cannot
//!   be measured (bucket unreachable, prefix truncated past the page cap) is
//!   omitted for that project — the page never fails because the bucket is
//!   slow. Egress is not tracked anywhere, so there is no egress kind.
//!   `durable_bytes` counts every byte under the fleet prefix that is not an
//!   R2 object: the D1 SQLite files and journals plus the co-located Cello
//!   engine state (DO snapshots, lease and fence artefacts) that shares the
//!   prefix. Backups under `backups/` are outside the fleet prefix and never
//!   counted. There is no separate DO kind and no per-database split.
//!
//! At-least-once: counter kinds are stable per `(project, kind, window)`,
//! but the storage gauges re-emit while their hour is current — a consumer
//! that polls across an hour boundary sees the gauge twice. Dedupe on
//! `(project, kind, window)`.

use axum::{
    extract::{Query, State},
    routing::get,
    Extension, Json, Router,
};

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::host::s3;
use crate::models::parse_time;
use crate::AppState;
use serde::{Deserialize, Serialize};

/// Default page size; the feed can span many minutes per project, so the cap
/// is wider than the audit trail's.
const DEFAULT_LIMIT: u16 = 100;
const MAX_LIMIT: u16 = 1000;
/// History is unbounded (per-minute rows accumulate), so an absent `since`
/// reads the last day only. Older windows are still reachable with an
/// explicit `since`.
const DEFAULT_SINCE_HOURS: i64 = 24;
/// S3 LIST pages per project for the storage gauges: 100 pages of 1000
/// keys. Past the cap the kind is omitted for that project (never partial:
/// a partial sum would read as an exact one downstream).
const STORAGE_MAX_PAGES: usize = 100;
const STORAGE_PAGE_KEYS: usize = 1000;
/// One S3 LIST deadline for the storage gauges: a hung store omits the kind
/// for that project (warned) instead of stalling the whole page. The native
/// call already carries its own 20 s transport timeout; this is the
/// per-request budget above it.
const STORAGE_GAUGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

/// One metering record.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UsageRecord {
    /// Project id (stable; Outer maps it through its labels).
    pub project: String,
    /// `requests`, `build_ms`, `cpu_ms`, `memory_bytes`, `log_bytes`,
    /// `durable_bytes` or `r2_bytes`.
    pub kind: String,
    /// Minute (`…T07:42:00Z`) for per-minute kinds, hour
    /// (`…T07:00:00Z`) for hourly kinds and gauges.
    pub window: String,
    /// Count, milliseconds, or bytes (never negative).
    pub value: i64,
    /// Intra-window resume position (`updated_at|id` for `build_ms`, empty
    /// otherwise): never serialized, so the wire shape is unchanged. Several
    /// terminal deploys can share one `(window, project, kind)`; without a
    /// tiebreak the cursor cannot advance past the first of them and the
    /// next page re-reads the same rows.
    #[serde(skip_serializing)]
    pub pos: String,
}

/// Keyset page of [`UsageRecord`]: `next_cursor` carries the next page's
/// `cursor`, and is `None` when this page is the last one.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UsagePage {
    /// Records in `(window, project, kind)` order, at most the limit.
    pub records: Vec<UsageRecord>,
    /// Cursor for the next page, if more records remain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Query shape of `GET /v2/usage`.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct UsageQuery {
    /// Last page's `next_cursor` (`window|project|kind`, with a
    /// `|updated_at|id` suffix when the page ended on a `build_ms` record);
    /// absent/empty starts from the first record at or after `since`.
    #[serde(default)]
    #[param(required = false)]
    pub cursor: Option<String>,
    /// Max records; defaults to 100, clamps to 1–1000.
    #[serde(default)]
    #[param(required = false, minimum = 1, maximum = 1000)]
    pub limit: Option<u16>,
    /// Narrow to one project. A value naming nothing reads as an empty
    /// page, never an error.
    #[serde(default)]
    #[param(required = false)]
    pub project: Option<String>,
    /// Narrow to one kind. Unknown kinds are 400 (never silently empty: a
    /// typo'd kind must not read as "no usage").
    #[serde(default)]
    #[param(required = false)]
    pub kind: Option<String>,
    /// Oldest window to include (ISO-8601); defaults to 24 h ago.
    #[serde(default)]
    #[param(required = false)]
    pub since: Option<String>,
}

/// v2 route table for this module. The parent merges it into the combined
/// `/v2` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    Router::new().route("/v2/usage", get(usage_handler))
}

/// OpenAPI surface of this module: the REST path plus the schemas it serves.
#[derive(utoipa::OpenApi)]
#[openapi(paths(usage_handler), components(schemas(UsageRecord, UsagePage)))]
pub(super) struct UsageApi;

/// The known kinds, for the `kind` filter's 400 and for the per-source fan-out.
const KINDS: &[&str] = &[
    "requests",
    "build_ms",
    "cpu_ms",
    "memory_bytes",
    "log_bytes",
    "durable_bytes",
    "r2_bytes",
];

/// A parsed page cursor: the `(window, project, kind)` triple plus the
/// optional intra-window resume position. Only `build_ms` pages carry a
/// position (several deploys share one window); every other kind keeps the
/// bare triple. Old bare-triple cursors still parse, so in-flight pagers
/// survive the upgrade.
struct UsageCursor {
    window: String,
    project: String,
    kind: String,
    pos: String,
}

/// Split a page cursor back into its triple plus the optional `build_ms`
/// resume position. Ids, kinds and ISO timestamps never hold `|`, so the
/// segments split cleanly; anything else is a 400, never a silently
/// restarted page.
fn split_cursor(cursor: &str) -> Result<UsageCursor, ApiError> {
    let bad = || ApiError::bad("cursor must be window|project|kind");
    let mut parts = cursor.split('|');
    let (Some(window), Some(project), Some(kind)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(bad());
    };
    // A `build_ms` resume carries `|updated_at|id`; nothing else may add
    // segments, so a 4-segment cursor is a 400 rather than a guess — and a
    // position on any other kind is a 400 too, never a silently ignored
    // extra (only `build_ms` pages mint positions via `page_cursor`).
    let pos = match (parts.next(), parts.next(), parts.next()) {
        (None, None, None) => String::new(),
        (Some(updated_at), Some(id), None) if !updated_at.is_empty() && !id.is_empty() => {
            format!("{updated_at}|{id}")
        }
        _ => return Err(bad()),
    };
    if window.is_empty() || project.is_empty() || !KINDS.contains(&kind) {
        return Err(bad());
    }
    if !pos.is_empty() && kind != "build_ms" {
        return Err(bad());
    }
    Ok(UsageCursor {
        window: window.to_string(),
        project: project.to_string(),
        kind: kind.to_string(),
        pos,
    })
}

fn page_cursor(record: &UsageRecord) -> String {
    if record.kind == "build_ms" && !record.pos.is_empty() {
        format!(
            "{}|{}|{}|{}",
            record.window, record.project, record.kind, record.pos
        )
    } else {
        format!("{}|{}|{}", record.window, record.project, record.kind)
    }
}

/// Truncate an ISO timestamp to its UTC minute (`…T07:42:11.123Z` →
/// `…T07:42:00Z`). Falls back to the raw value when it is not that long —
/// the row still sorts, it just keeps its own shape.
fn minute_of(iso: &str) -> String {
    match iso.get(..16) {
        Some(prefix) => format!("{prefix}:00Z"),
        None => iso.to_string(),
    }
}

/// Current UTC hour (`…T07:00:00Z`), the window of every gauge record.
fn current_hour() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:00:00Z").to_string()
}

/// Default `since`: 24 h ago, minute-truncated.
fn default_since() -> String {
    let since = chrono::Utc::now() - chrono::Duration::hours(DEFAULT_SINCE_HOURS);
    minute_of(&since.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// MCP/HTTP shared read: cursor-paged usage records, optionally narrowed to
/// one project or kind. Scope first (403): a grant that cannot read metering
/// learns nothing about any project's usage.
pub async fn read_usage(
    state: &AppState,
    access: &Access,
    query: UsageQuery,
) -> Result<UsagePage, ApiError> {
    if !access.allows(Scope::InstanceUsage, None, None) {
        audit_read(&state.pool, access, query.project.as_deref(), "denied").await;
        return Err(ApiError::forbidden(
            "reading usage requires the instance:usage scope",
        ));
    }
    // `allows` on an instance grant with an instance scope is exact; project
    // and target grants are refused above by the same check (their resource
    // is not `Instance`). Belt and braces: only instance grants proceed.
    if !matches!(access.resource, crate::authority::Resource::Instance) {
        audit_read(&state.pool, access, query.project.as_deref(), "denied").await;
        return Err(ApiError::forbidden(
            "reading usage requires the instance:usage scope",
        ));
    }
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
    let project = query.project.as_deref().filter(|p| !p.is_empty());
    let kinds: Vec<&str> = match query.kind.as_deref().filter(|k| !k.is_empty()) {
        None => KINDS.to_vec(),
        Some(raw) if KINDS.contains(&raw) => vec![raw],
        Some(_) => return Err(ApiError::bad("unknown usage kind")),
    };
    let since = match query.since.as_deref().filter(|s| !s.is_empty()) {
        None => default_since(),
        Some(raw) => {
            if parse_time(raw).is_none() {
                return Err(ApiError::bad("since must be ISO-8601"));
            }
            raw.to_string()
        }
    };
    let cursor = match query.cursor.as_deref().filter(|c| !c.is_empty()) {
        None => UsageCursor {
            window: String::new(),
            project: String::new(),
            kind: String::new(),
            pos: String::new(),
        },
        Some(raw) => split_cursor(raw)?,
    };
    // Per-source fan-out, each source's smallest rows first: the merged top
    // `limit + 1` can only hold a source's smallest `limit + 1` rows (any
    // used row has at most `limit` rows before it overall, hence within its
    // source), so fetching `limit + 1` per source is exact paging.
    let want = limit + 1;
    let mut merged: Vec<UsageRecord> = Vec::new();
    if kinds.contains(&"requests") {
        merged.extend(requests_after(&state.pool, project, &since, &cursor.window, want).await?);
    }
    if kinds.contains(&"build_ms") {
        merged.extend(
            builds_after(
                &state.pool,
                project,
                &since,
                &cursor.window,
                Some(cursor.pos.as_str()),
                want,
            )
            .await?,
        );
        merged.extend(
            build_checks_after(
                &state.pool,
                project,
                &since,
                &cursor.window,
                Some(cursor.pos.as_str()),
                want,
            )
            .await?,
        );
    }
    if kinds.contains(&"cpu_ms") || kinds.contains(&"memory_bytes") {
        merged.extend(
            hourly_after(&state.pool, project, &since, &cursor.window, &kinds, want).await?,
        );
    }
    if kinds.contains(&"log_bytes") {
        merged.extend(logs_after(&state.pool, project, &since, &cursor.window, want).await?);
    }
    if kinds
        .iter()
        .any(|k| *k == "durable_bytes" || *k == "r2_bytes")
    {
        merged.extend(storage_gauges(state, project, &since, &cursor.window, &kinds).await);
    }
    // The keyset filter: strictly past the cursor, at or after `since`. The
    // fourth element breaks ties inside one `(window, project, kind)` (only
    // `build_ms` carries a position; every other kind compares `""`).
    merged.retain(|r| {
        r.window >= since
            && (
                r.window.as_str(),
                r.project.as_str(),
                r.kind.as_str(),
                r.pos.as_str(),
            ) > (
                cursor.window.as_str(),
                cursor.project.as_str(),
                cursor.kind.as_str(),
                cursor.pos.as_str(),
            )
    });
    merged.sort_by(|a, b| {
        (
            a.window.as_str(),
            a.project.as_str(),
            a.kind.as_str(),
            a.pos.as_str(),
        )
            .cmp(&(
                b.window.as_str(),
                b.project.as_str(),
                b.kind.as_str(),
                b.pos.as_str(),
            ))
    });
    let has_more = merged.len() > limit;
    let mut records: Vec<UsageRecord> = merged.into_iter().take(limit).collect();
    let next_cursor = has_more.then(|| records.last().map(page_cursor)).flatten();
    // Re-sort defensively: the merge already orders, this is the page
    // invariant in one place.
    records.sort_by(|a, b| {
        (
            a.window.as_str(),
            a.project.as_str(),
            a.kind.as_str(),
            a.pos.as_str(),
        )
            .cmp(&(
                b.window.as_str(),
                b.project.as_str(),
                b.kind.as_str(),
                b.pos.as_str(),
            ))
    });
    audit_read(&state.pool, access, project, "ok").await;
    Ok(UsagePage {
        records,
        next_cursor,
    })
}

async fn audit_read(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project: Option<&str>,
    outcome: &str,
) {
    if let Err(e) = authority::write_audit(
        pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "usage.read".to_string(),
            project_id: project.map(str::to_string),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "usage audit append failed");
    }
}

/// Exact per-minute request counts at or after `floor`.
async fn requests_after(
    pool: &sqlx::SqlitePool,
    project: Option<&str>,
    since: &str,
    floor: &str,
    want: usize,
) -> Result<Vec<UsageRecord>, ApiError> {
    let at = since.max(floor);
    let rows: Vec<(String, String, i64)> = if let Some(project) = project {
        sqlx::query_as(
            "SELECT app_id, minute_ts, requests FROM edge_minute \
             WHERE app_id = ? AND minute_ts >= ? ORDER BY minute_ts ASC LIMIT ?",
        )
        .bind(project)
        .bind(at)
        .bind(want as i64)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as(
            "SELECT app_id, minute_ts, requests FROM edge_minute \
             WHERE minute_ts >= ? ORDER BY minute_ts ASC, app_id ASC LIMIT ?",
        )
        .bind(at)
        .bind(want as i64)
        .fetch_all(pool)
        .await
    }
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "usage requests read failed");
        ApiError::internal("internal error")
    })?;
    Ok(rows
        .into_iter()
        .map(|(project, window, value)| UsageRecord {
            project,
            kind: "requests".to_string(),
            window,
            value: value.max(0),
            pos: String::new(),
        })
        .collect())
}

/// One record per terminal deploy: wall ms from creation to close, windowed
/// by completion minute.
///
/// The keyset is `(updated_at, id)` in SQL, consistent with the minute
/// windowing: the completion minute is a truncation of `updated_at`, so
/// `substr(updated_at, 1, 16)` at or past the floor minute is exactly
/// `minute_of(updated_at)` at or past the floor. Within the floor minute
/// the cursor's `(updated_at, id)` position resumes past already-returned
/// rows; without a position every row of the minute is in play. An absent
/// position binds `""`, which sorts before every real timestamp, so the
/// same predicate serves both cases. The `ORDER BY` matches the predicate,
/// so page 2+ continues where the previous page stopped instead of
/// re-reading the first rows.
async fn builds_after(
    pool: &sqlx::SqlitePool,
    project: Option<&str>,
    since: &str,
    floor: &str,
    pos: Option<&str>,
    want: usize,
) -> Result<Vec<UsageRecord>, ApiError> {
    // Terminal rows never change, so completion order is stable paging.
    // The position is the cursor's `updated_at|id` (or empty for a plain
    // minute floor); splitting keeps a stray `|` from shifting the keyset.
    let (pos_updated_at, pos_id) = pos.and_then(|raw| raw.rsplit_once('|')).unwrap_or(("", ""));
    let rows: Vec<(String, String, String, String)> = if let Some(project) = project {
        sqlx::query_as(
            "SELECT app_id, created_at, updated_at, id FROM deploy \
             WHERE app_id = ? AND status IN ('success','failed','cancelled','stalled') \
             AND (substr(updated_at, 1, 16) > substr(?, 1, 16) \
             OR (substr(updated_at, 1, 16) = substr(?, 1, 16) \
             AND (updated_at > ? OR (updated_at = ? AND id > ?)))) \
             ORDER BY updated_at ASC, id ASC LIMIT ?",
        )
        .bind(project)
        .bind(floor)
        .bind(floor)
        .bind(pos_updated_at)
        .bind(pos_updated_at)
        .bind(pos_id)
        .bind(want as i64)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as(
            "SELECT app_id, created_at, updated_at, id FROM deploy \
             WHERE status IN ('success','failed','cancelled','stalled') \
             AND (substr(updated_at, 1, 16) > substr(?, 1, 16) \
             OR (substr(updated_at, 1, 16) = substr(?, 1, 16) \
             AND (updated_at > ? OR (updated_at = ? AND id > ?)))) \
             ORDER BY updated_at ASC, id ASC LIMIT ?",
        )
        .bind(floor)
        .bind(floor)
        .bind(pos_updated_at)
        .bind(pos_updated_at)
        .bind(pos_id)
        .bind(want as i64)
        .fetch_all(pool)
        .await
    }
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "usage builds read failed");
        ApiError::internal("internal error")
    })?;
    let mut records = Vec::new();
    for (project, created_at, updated_at, id) in rows {
        let window = minute_of(&updated_at);
        if window.as_str() < since || window.as_str() < floor {
            continue;
        }
        let ms = match (parse_time(&created_at), parse_time(&updated_at)) {
            (Some(start), Some(end)) => (end - start).num_milliseconds().max(0),
            _ => continue,
        };
        records.push(UsageRecord {
            project,
            kind: "build_ms".to_string(),
            window,
            value: ms,
            pos: format!("{updated_at}|{id}"),
        });
        if records.len() >= want {
            break;
        }
    }
    Ok(records)
}

/// Non-serving build checks meter like deploys: one `build_ms` record per
/// terminal `project_build` row, wall ms from acceptance to close, windowed
/// by completion minute. Same keyset shape as [`builds_after`] (`updated_at`,
/// `id`), so the merged `build_ms` page keeps one total order across both
/// tables (ids are UUIDs; a tie inside a minute resumes by id).
async fn build_checks_after(
    pool: &sqlx::SqlitePool,
    project: Option<&str>,
    since: &str,
    floor: &str,
    pos: Option<&str>,
    want: usize,
) -> Result<Vec<UsageRecord>, ApiError> {
    let (pos_updated_at, pos_id) = pos.and_then(|raw| raw.rsplit_once('|')).unwrap_or(("", ""));
    let rows: Vec<(String, String, String, String)> = if let Some(project) = project {
        sqlx::query_as(
            "SELECT project_id, created_at, updated_at, id FROM project_build \
             WHERE project_id = ? AND status IN ('success','failed','stale') \
             AND (substr(updated_at, 1, 16) > substr(?, 1, 16) \
             OR (substr(updated_at, 1, 16) = substr(?, 1, 16) \
             AND (updated_at > ? OR (updated_at = ? AND id > ?)))) \
             ORDER BY updated_at ASC, id ASC LIMIT ?",
        )
        .bind(project)
        .bind(floor)
        .bind(floor)
        .bind(pos_updated_at)
        .bind(pos_updated_at)
        .bind(pos_id)
        .bind(want as i64)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as(
            "SELECT project_id, created_at, updated_at, id FROM project_build \
             WHERE status IN ('success','failed','stale') \
             AND (substr(updated_at, 1, 16) > substr(?, 1, 16) \
             OR (substr(updated_at, 1, 16) = substr(?, 1, 16) \
             AND (updated_at > ? OR (updated_at = ? AND id > ?)))) \
             ORDER BY updated_at ASC, id ASC LIMIT ?",
        )
        .bind(floor)
        .bind(floor)
        .bind(pos_updated_at)
        .bind(pos_updated_at)
        .bind(pos_id)
        .bind(want as i64)
        .fetch_all(pool)
        .await
    }
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "usage build-check read failed");
        ApiError::internal("internal error")
    })?;
    let mut records = Vec::new();
    for (project, created_at, updated_at, id) in rows {
        let window = minute_of(&updated_at);
        if window.as_str() < since || window.as_str() < floor {
            continue;
        }
        let ms = match (parse_time(&created_at), parse_time(&updated_at)) {
            (Some(start), Some(end)) => (end - start).num_milliseconds().max(0),
            _ => continue,
        };
        records.push(UsageRecord {
            project,
            kind: "build_ms".to_string(),
            window,
            value: ms,
            pos: format!("{updated_at}|{id}"),
        });
        if records.len() >= want {
            break;
        }
    }
    Ok(records)
}

/// Hourly CPU and memory from the rollups, summed (CPU) or maxed (memory
/// peak) across the project's environments.
async fn hourly_after(
    pool: &sqlx::SqlitePool,
    project: Option<&str>,
    since: &str,
    floor: &str,
    kinds: &[&str],
    want: usize,
) -> Result<Vec<UsageRecord>, ApiError> {
    let at = since.max(floor);
    let rows: Vec<(String, String, i64, i64)> = if let Some(project) = project {
        sqlx::query_as(
            "SELECT app_id, bucket_hour, SUM(cpu_ms), MAX(mem_max_bytes) \
             FROM metrics.app_hour WHERE app_id = ? AND bucket_hour >= ? \
             GROUP BY app_id, bucket_hour ORDER BY bucket_hour ASC LIMIT ?",
        )
        .bind(project)
        .bind(at)
        .bind(want as i64)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as(
            "SELECT app_id, bucket_hour, SUM(cpu_ms), MAX(mem_max_bytes) \
             FROM metrics.app_hour WHERE bucket_hour >= ? \
             GROUP BY app_id, bucket_hour ORDER BY bucket_hour ASC, app_id ASC LIMIT ?",
        )
        .bind(at)
        .bind(want as i64)
        .fetch_all(pool)
        .await
    }
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "usage hourly read failed");
        ApiError::internal("internal error")
    })?;
    let mut records = Vec::with_capacity(rows.len() * 2);
    for (project, window, cpu_ms, mem_max) in rows {
        if kinds.contains(&"cpu_ms") {
            records.push(UsageRecord {
                project: project.clone(),
                kind: "cpu_ms".to_string(),
                window: window.clone(),
                value: cpu_ms.max(0),
                pos: String::new(),
            });
        }
        if kinds.contains(&"memory_bytes") {
            records.push(UsageRecord {
                project,
                kind: "memory_bytes".to_string(),
                window,
                value: mem_max.max(0),
                pos: String::new(),
            });
        }
    }
    Ok(records)
}

/// Log bytes per project-hour, summed across environments.
async fn logs_after(
    pool: &sqlx::SqlitePool,
    project: Option<&str>,
    since: &str,
    floor: &str,
    want: usize,
) -> Result<Vec<UsageRecord>, ApiError> {
    // `app_log` rows are raw per-line bytes; the hour grouping happens here
    // (the table has no hour column), bounded to the newest `want` groups.
    let rows: Vec<(String, i64, i64)> = if let Some(project) = project {
        sqlx::query_as(
            "SELECT app_id, ts_us, LENGTH(body) FROM metrics.app_log \
             WHERE app_id = ? ORDER BY ts_us DESC LIMIT ?",
        )
        .bind(project)
        .bind((want * 200) as i64)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as(
            "SELECT app_id, ts_us, LENGTH(body) FROM metrics.app_log \
             ORDER BY ts_us DESC LIMIT ?",
        )
        .bind((want * 200) as i64)
        .fetch_all(pool)
        .await
    }
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "usage logs read failed");
        ApiError::internal("internal error")
    })?;
    use std::collections::BTreeMap;
    let mut hours: BTreeMap<(String, String), i64> = BTreeMap::new();
    for (project, ts_us, bytes) in rows {
        let window = hour_of_ts(ts_us);
        if window.as_str() < since || window.as_str() < floor {
            continue;
        }
        *hours.entry((project, window)).or_default() += bytes.max(0);
        if hours.len() >= want {
            break;
        }
    }
    Ok(hours
        .into_iter()
        .map(|((project, window), value)| UsageRecord {
            project,
            kind: "log_bytes".to_string(),
            window,
            value,
            pos: String::new(),
        })
        .collect())
}

/// Microsecond epoch → UTC hour (`…T07:00:00Z`). Out-of-range stamps map to
/// the epoch hour rather than panicking the page.
fn hour_of_ts(ts_us: i64) -> String {
    match chrono::DateTime::from_timestamp_micros(ts_us) {
        Some(ts) => ts.format("%Y-%m-%dT%H:00:00Z").to_string(),
        None => "1970-01-01T00:00:00Z".to_string(),
    }
}

/// Storage gauges for the current hour: `r2_bytes` under the fleet prefix's
/// `r2/` segment, `durable_bytes` everything else there. Measured live at read
/// time; a project whose prefix cannot be listed exactly is omitted (warned),
/// never estimated.
async fn storage_gauges(
    state: &AppState,
    project: Option<&str>,
    since: &str,
    floor: &str,
    kinds: &[&str],
) -> Vec<UsageRecord> {
    let window = current_hour();
    if window.as_str() < since || window.as_str() < floor {
        return Vec::new();
    }
    let apps: Vec<crate::models::App> = match project {
        Some(id) => match crate::db::get_app(&state.pool, id).await {
            Ok(Some(app)) => vec![app],
            _ => Vec::new(),
        },
        None => crate::db::list_apps(&state.pool).await.unwrap_or_default(),
    };
    let mut records = Vec::new();
    for app in apps {
        let (r2, d1) = match measure_storage(state, &app).await {
            Some(sizes) => sizes,
            None => continue,
        };
        if kinds.contains(&"r2_bytes") {
            records.push(UsageRecord {
                project: app.id.clone(),
                kind: "r2_bytes".to_string(),
                window: window.clone(),
                value: r2,
                pos: String::new(),
            });
        }
        if kinds.contains(&"durable_bytes") {
            records.push(UsageRecord {
                project: app.id.clone(),
                kind: "durable_bytes".to_string(),
                window: window.clone(),
                value: d1,
                pos: String::new(),
            });
        }
    }
    records
}

/// `(r2_bytes, durable_bytes)` for one project, or `None` when the prefix cannot
/// be listed exactly (truncated past the page cap, bucket unreachable): the
/// caller omits the kind rather than guessing.
async fn measure_storage(state: &AppState, app: &crate::models::App) -> Option<(i64, i64)> {
    let (bucket, prefix) = split_bucket_uri(&app.fleet_bucket)?;
    let mut r2_bytes: u64 = 0;
    let mut other_bytes: u64 = 0;
    let mut continuation: Option<String> = None;
    for _ in 0..STORAGE_MAX_PAGES {
        // One bounded LIST per project: a hung store must not stall the
        // whole page. A timeout omits the kind for this project (warned),
        // like any other listing failure — never a partial sum.
        let listed = tokio::time::timeout(
            STORAGE_GAUGE_TIMEOUT,
            s3::s3_list_page(
                &state.config,
                &bucket,
                &prefix,
                None,
                STORAGE_PAGE_KEYS,
                continuation.as_deref(),
            ),
        )
        .await;
        let page = match listed {
            Ok(Ok(page)) => page,
            Ok(Err(e)) => {
                tracing::warn!(project = %app.id, error = %format!("{e:#}"), "storage gauge list failed; omitting");
                return None;
            }
            Err(_) => {
                tracing::warn!(project = %app.id, "storage gauge list timed out; omitting");
                return None;
            }
        };
        for object in &page.objects {
            if object
                .key
                .strip_prefix(&prefix)
                .is_some_and(|rest| rest.starts_with("r2/"))
            {
                r2_bytes += object.size;
            } else {
                other_bytes += object.size;
            }
        }
        continuation = page.next;
        if continuation.is_none() {
            return Some((
                r2_bytes.min(i64::MAX as u64) as i64,
                other_bytes.min(i64::MAX as u64) as i64,
            ));
        }
    }
    tracing::warn!(project = %app.id, "storage gauge truncated past the page cap; omitting");
    None
}

/// `s3://bucket/prefix` → `(bucket, prefix)`. Relative or malformed fleet
/// buckets (tests, dev) measure nothing instead of mismeasuring.
fn split_bucket_uri(uri: &str) -> Option<(String, String)> {
    let rest = uri.strip_prefix("s3://")?;
    let (bucket, prefix) = match rest.split_once('/') {
        Some((bucket, prefix)) => (bucket, prefix),
        None => (rest, ""),
    };
    if bucket.is_empty() || prefix.is_empty() {
        return None;
    }
    Some((bucket.to_string(), format!("{prefix}/").replace("//", "/")))
}

#[utoipa::path(
    get,
    path = "/v2/usage",
    params(UsageQuery),
    responses((status = 200, description = "Cursor-paged metering records", body = UsagePage)),
    security(("grant" = []))
)]
async fn usage_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Query(query): Query<UsageQuery>,
) -> Result<Json<UsagePage>, ApiError> {
    read_usage(&state, &access, query).await.map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::authority::{Resource, Scope};
    use crate::models::{new_id, now_iso};
    use tower::ServiceExt;

    /// A real instance grant minted in runner SQLite, authenticated back to
    /// an [`Access`] for the service calls (plus its bearer for HTTP).
    async fn instance_grant(pool: &sqlx::SqlitePool, scopes: &[Scope]) -> (Access, String) {
        let principal = new_id();
        crate::authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        let access = crate::authority::authenticate(pool, &bearer)
            .await
            .expect("db")
            .expect("grant authenticates");
        (access, bearer)
    }

    async fn http(
        h: &Harness,
        path: &str,
        bearer: Option<&str>,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        let mut builder = axum::http::Request::builder().method("GET").uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let res = h
            .router
            .clone()
            .oneshot(builder.body(axum::body::Body::empty()).expect("request"))
            .await
            .expect("router call");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, value)
    }

    #[test]
    fn cursor_round_trips() {
        let record = UsageRecord {
            project: "abc".to_string(),
            kind: "requests".to_string(),
            window: "2026-12-09T07:42:00Z".to_string(),
            value: 3,
            pos: String::new(),
        };
        let cursor = page_cursor(&record);
        assert_eq!(cursor, "2026-12-09T07:42:00Z|abc|requests");
        let parsed = split_cursor(&cursor).expect("round trip");
        assert_eq!(
            (parsed.window, parsed.project, parsed.kind, parsed.pos),
            (record.window, record.project, record.kind, String::new())
        );
        // A `build_ms` cursor carries the intra-window position.
        let build = UsageRecord {
            project: "abc".to_string(),
            kind: "build_ms".to_string(),
            window: "2026-12-09T07:42:00Z".to_string(),
            value: 9,
            pos: "2026-12-09T07:42:11Z|def".to_string(),
        };
        let cursor = page_cursor(&build);
        assert_eq!(
            cursor,
            "2026-12-09T07:42:00Z|abc|build_ms|2026-12-09T07:42:11Z|def"
        );
        let parsed = split_cursor(&cursor).expect("positional round trip");
        assert_eq!(parsed.pos, "2026-12-09T07:42:11Z|def");
        // Old bare-triple cursors still parse (in-flight pagers survive).
        assert!(split_cursor("2026-12-09T07:42:00Z|abc|build_ms").is_ok());
        assert!(split_cursor("no-separators").is_err());
        assert!(split_cursor("w|p|bogus").is_err());
        assert!(split_cursor("w|p|requests|only-four").is_err());
        assert!(split_cursor("w|p|requests|||").is_err());
        // A position on any other kind is a 400, never a silently accepted
        // extra: only `build_ms` pages mint positions.
        assert!(split_cursor("w|p|requests|2026-12-09T07:42:11Z|def").is_err());
        assert!(split_cursor("w|p|cpu_ms|2026-12-09T07:42:11Z|def").is_err());
        assert!(split_cursor("w|p|build_ms|2026-12-09T07:42:11Z|def").is_ok());
        assert_eq!(
            minute_of("2026-12-09T07:42:11.123Z"),
            "2026-12-09T07:42:00Z"
        );
    }

    #[test]
    fn bucket_uri_splits() {
        assert_eq!(
            split_bucket_uri("s3://noite/fleets/shop"),
            Some(("noite".to_string(), "fleets/shop/".to_string()))
        );
        assert!(split_bucket_uri("fleets/shop").is_none());
        assert!(split_bucket_uri("s3://noite").is_none());
    }

    /// The usage feed needs `instance:usage`: no bearer is 401, a
    /// project-scoped data grant is 403, and the service grant from the
    /// closed set reads (possibly empty) pages.
    #[tokio::test]
    async fn usage_plane_auth() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-auth").await;

        let (status, _) = http(&h, "/v2/usage", None).await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);

        let principal = new_id();
        crate::authority::create_principal(&h.state.pool, &principal, "operator", "test")
            .await
            .expect("principal");
        let (_, bearer) = grants::create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: vec![Scope::ProjectDataRead],
                resource: Resource::Project {
                    project_id: app.id.clone(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("mint");
        let (status, _) = http(&h, "/v2/usage", Some(&bearer)).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);

        // Unknown kinds are 400, never silently empty.
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let (status, _) = http(&h, "/v2/usage?kind=bogus", Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        h.finish().await;
    }

    /// Requests recorded in `edge_minute` surface verbatim; cursors advance
    /// past them and unknown projects read as empty pages.
    #[tokio::test]
    async fn usage_requests_round_trip() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-req").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        for (window, requests) in [
            ("2026-12-09T07:41:00Z", 11_i64),
            ("2026-12-09T07:42:00Z", 17_i64),
        ] {
            sqlx::query("INSERT INTO edge_minute (app_id, minute_ts, requests) VALUES (?, ?, ?)")
                .bind(&app.id)
                .bind(window)
                .bind(requests)
                .execute(&h.state.pool)
                .await
                .expect("seed minute");
        }
        let window = "2026-12-09T07:42:00Z";
        let (status, page) = http(
            &h,
            &format!("/v2/usage?project={}&kind=requests&limit=1", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].get("window").and_then(|v| v.as_str()),
            Some("2026-12-09T07:41:00Z")
        );
        assert_eq!(records[0].get("value").and_then(|v| v.as_i64()), Some(11));
        assert_eq!(
            records[0].get("project").and_then(|v| v.as_str()),
            Some(app.id.as_str())
        );
        let cursor = page
            .get("nextCursor")
            .and_then(|v| v.as_str())
            .expect("cursor");
        let (status, next) = http(
            &h,
            &format!("/v2/usage?project={}&kind=requests&cursor={cursor}", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let second = next
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(second.len(), 1);
        assert_eq!(
            second[0].get("window").and_then(|v| v.as_str()),
            Some(window)
        );
        assert_eq!(second[0].get("value").and_then(|v| v.as_i64()), Some(17));
        assert!(
            next.get("nextCursor").is_none(),
            "last page carries no cursor"
        );
        // Unknown projects read as empty pages, never errors.
        let (status, empty) =
            http(&h, "/v2/usage?project=nope&kind=requests", Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            empty
                .get("records")
                .and_then(|v| v.as_array())
                .map(|v| v.len()),
            Some(0)
        );
        h.finish().await;
    }

    /// Terminal deploys surface as `build_ms` windowed by completion minute;
    /// in-flight rows never do.
    #[tokio::test]
    async fn usage_builds_from_terminal_deploys() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-build").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let now = now_iso();
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind("abc")
        .bind("success")
        .bind("2026-12-09T07:40:00.000Z")
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .expect("seed deploy");
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind("def")
        .bind("building")
        .bind("2026-12-09T07:40:00.000Z")
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .expect("seed in-flight deploy");
        let (status, page) = http(
            &h,
            &format!("/v2/usage?project={}&kind=build_ms", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1, "only the terminal row reports");
        assert_eq!(
            records[0].get("kind").and_then(|v| v.as_str()),
            Some("build_ms")
        );
        assert!(
            records[0]
                .get("value")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                > 0
        );
        h.finish().await;
    }

    /// Terminal non-serving build checks meter exactly like deploys: one
    /// `build_ms` record each, and a mixed minute pages across both tables
    /// without dropping or duplicating a row.
    #[tokio::test]
    async fn usage_build_ms_merges_deploys_and_build_checks() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-build-check").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind("abc")
        .bind("success")
        .bind("2026-12-09T07:40:00.000Z")
        .bind("2026-12-09T07:40:11.000Z")
        .execute(&h.state.pool)
        .await
        .expect("seed deploy");
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, created_at, updated_at, finished_at) \
             VALUES (?, ?, 'refs/drafts/d1', 'def', '', 'success', '', 0, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind("2026-12-09T07:40:01.000Z")
        .bind("2026-12-09T07:40:31.000Z")
        .bind("2026-12-09T07:40:31.000Z")
        .execute(&h.state.pool)
        .await
        .expect("seed build check");
        let mut cursor: Option<String> = None;
        let mut windows = Vec::new();
        for _ in 0..3 {
            let uri = match &cursor {
                Some(cursor) => format!(
                    "/v2/usage?project={}&kind=build_ms&limit=1&cursor={cursor}",
                    app.id
                ),
                None => format!("/v2/usage?project={}&kind=build_ms&limit=1", app.id),
            };
            let (status, page) = http(&h, &uri, Some(&service)).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            for record in page
                .get("records")
                .and_then(|v| v.as_array())
                .expect("records")
            {
                windows.push(record.get("value").and_then(|v| v.as_i64()).expect("value"));
            }
            cursor = page
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        windows.sort_unstable();
        assert_eq!(windows, vec![11_000, 30_000]);
        h.finish().await;
    }

    /// Five terminal deploys in one minute walk exactly once with `limit=2`:
    /// the old page-2 SQL re-read the first rows (no floor in SQL) and the
    /// minute-level cursor dropped same-window ties, so records vanished.
    #[tokio::test]
    async fn usage_builds_cursor_walk_exact() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-walk").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let mut expected = Vec::new();
        let base = chrono::Utc::now();
        for i in 0..5 {
            // Distinct completion seconds about a minute ago: distinct wall
            // ms, all inside the default 24 h `since`.
            let updated = base - chrono::Duration::seconds(60 + i);
            let created = updated - chrono::Duration::seconds(120 + i);
            let fmt = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
            let created_s = fmt(created);
            let updated_s = fmt(updated);
            let ms = (updated - created).num_milliseconds();
            expected.push(ms);
            sqlx::query(
                "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id())
            .bind(&app.id)
            .bind(format!("walk{i}"))
            .bind("success")
            .bind(&created_s)
            .bind(&updated_s)
            .execute(&h.state.pool)
            .await
            .expect("seed deploy");
        }
        expected.sort_unstable();
        let mut seen: Vec<i64> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..4 {
            let uri = match &cursor {
                None => format!("/v2/usage?project={}&kind=build_ms&limit=2", app.id),
                Some(c) => format!(
                    "/v2/usage?project={}&kind=build_ms&limit=2&cursor={c}",
                    app.id
                ),
            };
            let (status, page) = http(&h, &uri, Some(&service)).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            let records = page
                .get("records")
                .and_then(|v| v.as_array())
                .expect("records");
            for record in records {
                seen.push(record.get("value").and_then(|v| v.as_i64()).expect("ms"));
            }
            cursor = page
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        seen.sort_unstable();
        assert_eq!(seen, expected, "all five builds exactly once");
        assert!(cursor.is_none(), "the walk terminates");
        h.finish().await;
    }

    /// Hourly rollups and log bytes surface under their kinds with hour windows.
    #[tokio::test]
    async fn usage_hourly_and_logs() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-hour").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let hour = "2026-01-05T07:00:00Z";
        sqlx::query(
            "INSERT INTO metrics.app_hour (app_id, environment_id, bucket_hour, requests, cpu_ms, mem_max_bytes) VALUES (?, '', ?, 5, 120, 8192)",
        )
        .bind(&app.id)
        .bind(hour)
        .execute(&h.state.pool)
        .await
        .expect("seed hour");
        let now = chrono::Utc::now().timestamp_micros();
        sqlx::query(
            "INSERT INTO metrics.app_log (app_id, environment_id, ts_us, body) VALUES (?, '', ?, 'hello')",
        )
        .bind(&app.id)
        .bind(now)
        .execute(&h.state.pool)
        .await
        .expect("seed log");
        let (status, page) = http(
            &h,
            &format!("/v2/usage?project={}&kind=cpu_ms", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        // The seeded 2026 hour predates the default 24 h `since`; an
        // explicit `since` reaches it.
        assert_eq!(records.len(), 0);
        let (status, page) = http(
            &h,
            &format!(
                "/v2/usage?project={}&kind=cpu_ms&since=2026-01-01T00:00:00Z",
                app.id
            ),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].get("value").and_then(|v| v.as_i64()), Some(120));
        let (status, page) = http(
            &h,
            &format!("/v2/usage?project={}&kind=log_bytes", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1, "this hour's log bytes report");
        assert_eq!(records[0].get("value").and_then(|v| v.as_i64()), Some(5));
        h.finish().await;
    }
}
