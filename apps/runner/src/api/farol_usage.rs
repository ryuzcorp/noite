//! `GET /api/v1/usage`: the service-plane metering feed (stack spec §4.7).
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
//!   project's environments and both sources — the OTel `app_log` lines
//!   and the fleet stdout/stderr journal — from the durable hourly
//!   aggregates (`metrics.app_log_bytes_hour`), never re-derived from the
//!   raw rings, so ring retention (24 h / 2,000 lines, project log
//!   retention) cannot un-count a metered line. Counts are UTF-8 bytes of
//!   the stored bodies. The aggregates prune with the other hourly
//!   counters (`telemetry_retention_days`, per-project retention aside).
//! - `d1_bytes`: the authoritative D1 byte gauge for a project, read from the
//!   durable row the bounded background sampler writes (`host::d1_usage`),
//!   never measured on this request. Window and `sampledAt` name the last
//!   complete sample (not necessarily the current hour); a stored sample
//!   whose serving-config revision no longer matches the app, or that could
//!   not be measured completely, is absent — unknown, never zero. Zero is
//!   explicit only when every configured database is proven never
//!   materialized. `durable_bytes` is a different, coarser gauge (all
//!   non-R2 fleet-prefix bytes incl. engine state) and is never the D1 meter.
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
//! - `void_cas_bytes` / `void_cas_blobs`: the project's current Void upload
//!   CAS inventory (worker modules, original-source archives and assets),
//!   as counted by the CAS GC's paginated listing pass (last completed
//!   page cycle; absent until the first sweep). `void_cas_gc_bytes` /
//!   `void_cas_gc_blobs` are per-project-hour counters of orphaned CAS
//!   blobs the GC deleted in that hour.
//!
//! Wire identity and cursor semantics (`feedVersion: 3`): every record carries
//! a stable `recordId` (never an index; build records name their persisted
//! receipt) so a minute window holding several builds does not collapse them.
//! Every non-empty page carries `resumeCursor`, the cursor of the last
//! emitted record — including the final page — while `nextCursor` keeps its
//! has-more-only meaning. Consumers commit `resumeCursor` as their checkpoint.
//! Version 3 is additive on v2: the same IDs, resume cursor and `d1_bytes`
//! samples, plus the optional measured `builderMs` below.
//!
//! Build `value` is admission-to-terminal wall clock, not measured builder
//! time. `source` names the persisted receipt (`deploy` or `build`) and
//! `gapMs`, when the receipt records a start, is the pre-build queue time
//! included in the value. `builderMs`, when the receipt persisted schema
//! 303's `build_stage_ms`, is the measured tenant builder-stage time (CI
//! workflow, package install and build command) only — never estimated from
//! `value` or `gapMs`. A measured sub-millisecond stage is a real `0`; an
//! absent measurement is omitted (unknown), including pre-build rejects,
//! crashed runs and rows written before the measurement existed.
//!
//! At-least-once: counter kinds are stable per `(project, kind, window)`,
//! but the storage gauges re-emit while their hour is current — a consumer
//! that polls across an hour boundary sees the gauge twice. Dedupe on
//! `(project, kind, window, recordId)`; for pre-v2 feeds, `(project, kind,
//! window)`.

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
    /// `d1_bytes`, `durable_bytes`, `r2_bytes`, `void_cas_bytes`,
    /// `void_cas_blobs`, `void_cas_gc_bytes` or `void_cas_gc_blobs`.
    pub kind: String,
    /// Minute (`…T07:42:00Z`) for per-minute kinds, hour
    /// (`…T07:00:00Z`) for hourly kinds and gauges.
    pub window: String,
    /// Count, milliseconds, or bytes (never negative).
    pub value: i64,
    /// Stable wire identity, never an index. `build_ms` records name their
    /// persisted receipt (`build_ms:deploy:<id>` / `build_ms:build:<id>`);
    /// every other kind is `<kind>:<project>:<window>`.
    pub record_id: String,
    /// Exact sample time (`d1_bytes` only); absent for live-measured kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampled_at: Option<String>,
    /// `build_ms` only: which persisted receipt the wall-clock value came
    /// from (`deploy` or `build`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// `build_ms` only: milliseconds between admission and the recorded
    /// build start (pre-build queue), when the receipt has `started_at`.
    /// Never a claim about measured builder time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap_ms: Option<i64>,
    /// `build_ms` only: the persisted schema-303 `build_stage_ms`
    /// measurement — tenant install/workflow/build-command window — when the
    /// receipt stored one. Never estimated from `value` or `gapMs`; omitted
    /// when unknown, and a measured sub-millisecond stage is a real `0`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builder_ms: Option<i64>,
    /// Intra-window resume position (`updated_at|id` for `build_ms`, empty
    /// otherwise): never serialized, so the wire shape is unchanged. Several
    /// terminal deploys can share one `(window, project, kind)`; without a
    /// tiebreak the cursor cannot advance past the first of them and the
    /// next page re-reads the same rows.
    #[serde(skip_serializing)]
    pub pos: String,
}

/// Keyset page of [`UsageRecord`]: `next_cursor` carries the next page's
/// `cursor` and is `None` on the last page, while `resume_cursor` names the
/// last emitted record on every non-empty page (the final one included).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UsagePage {
    /// Feed semantics version: 3 certifies v2's stable `recordId` on every
    /// record, `resumeCursor` on every non-empty page and revision-checked
    /// `d1_bytes` samples, plus the optional measured `builderMs` on
    /// `build_ms` attempts. Additive on v2; absent on pre-v2 feeds.
    pub feed_version: u32,
    /// Records in `(window, project, kind)` order, at most the limit.
    pub records: Vec<UsageRecord>,
    /// Cursor for the next page, only when more records remain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Cursor of the last emitted record, on every non-empty page (the final
    /// page included). Committing it as a checkpoint never re-reads a row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_cursor: Option<String>,
}

/// Query shape of `GET /api/v1/usage`.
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
/// `/api/v1` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new().farol_route("/usage", get(usage_handler))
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
    "d1_bytes",
    "durable_bytes",
    "r2_bytes",
    "void_cas_bytes",
    "void_cas_blobs",
    "void_cas_gc_bytes",
    "void_cas_gc_blobs",
];

/// This build's feed semantics (`UsagePage::feed_version`).
const FEED_VERSION: u32 = 3;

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

/// Stable identity for counter/gauge rows: one persisted `(kind, project,
/// window)` cell. Never an index.
fn cell_id(kind: &str, project: &str, window: &str) -> String {
    format!("{kind}:{project}:{window}")
}

/// Stable identity for one terminal build attempt: the persisted receipt's
/// table plus its row id, so several attempts in the same minute stay
/// distinct even though the wire `pos` is not serialized.
fn attempt_id(table: &str, id: &str) -> String {
    format!("build_ms:{table}:{id}")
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
        merged.extend(
            logs_after(
                &state.pool,
                project,
                &since,
                &cursor.window,
                &cursor.project,
                &cursor.kind,
                want,
            )
            .await?,
        );
    }
    if kinds.contains(&"d1_bytes") {
        merged.extend(d1_gauges(state, project, &since, &cursor.window).await);
    }
    if kinds
        .iter()
        .any(|k| *k == "durable_bytes" || *k == "r2_bytes")
    {
        merged.extend(storage_gauges(state, project, &since, &cursor.window, &kinds).await);
    }
    if kinds
        .iter()
        .any(|k| *k == "void_cas_bytes" || *k == "void_cas_blobs")
    {
        merged.extend(void_cas_gauges(state, project, &since, &cursor.window, &kinds).await);
    }
    if kinds
        .iter()
        .any(|k| *k == "void_cas_gc_bytes" || *k == "void_cas_gc_blobs")
    {
        merged.extend(
            void_cas_gc_after(
                &state.pool,
                project,
                &since,
                &cursor.window,
                &cursor.project,
                &cursor.kind,
                &kinds,
                want,
            )
            .await?,
        );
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
    let resume_cursor = records.last().map(page_cursor);
    let next_cursor = has_more.then(|| resume_cursor.clone()).flatten();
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
        feed_version: FEED_VERSION,
        records,
        next_cursor,
        resume_cursor,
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
            record_id: cell_id("requests", &project, &window),
            project,
            kind: "requests".to_string(),
            window,
            value: value.max(0),
            pos: String::new(),
            sampled_at: None,
            source: None,
            gap_ms: None,
            builder_ms: None,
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
    let rows: Vec<(String, String, String, String, Option<i64>)> = if let Some(project) = project {
        sqlx::query_as(
            "SELECT app_id, created_at, updated_at, id, build_stage_ms FROM deploy \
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
            "SELECT app_id, created_at, updated_at, id, build_stage_ms FROM deploy \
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
    for (project, created_at, updated_at, id, builder_ms) in rows {
        let window = minute_of(&updated_at);
        if window.as_str() < since || window.as_str() < floor {
            continue;
        }
        let ms = match (parse_time(&created_at), parse_time(&updated_at)) {
            (Some(start), Some(end)) => (end - start).num_milliseconds().max(0),
            _ => continue,
        };
        records.push(UsageRecord {
            record_id: attempt_id("deploy", &id),
            project,
            kind: "build_ms".to_string(),
            window,
            value: ms,
            pos: format!("{updated_at}|{id}"),
            sampled_at: None,
            source: Some("deploy".to_string()),
            gap_ms: None,
            builder_ms,
        });
        if records.len() >= want {
            break;
        }
    }
    Ok(records)
}

/// One terminal build-check row: `(project, created_at, updated_at, id,
/// started_at, build_stage_ms)`.
type BuildCheckRow = (String, String, String, String, Option<String>, Option<i64>);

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
    let rows: Vec<BuildCheckRow> =
        if let Some(project) = project {
            sqlx::query_as(
                "SELECT project_id, created_at, updated_at, id, started_at, build_stage_ms FROM project_build \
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
                "SELECT project_id, created_at, updated_at, id, started_at, build_stage_ms FROM project_build \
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
    for (project, created_at, updated_at, id, started_at, builder_ms) in rows {
        let window = minute_of(&updated_at);
        if window.as_str() < since || window.as_str() < floor {
            continue;
        }
        let (created, finished) = match (parse_time(&created_at), parse_time(&updated_at)) {
            (Some(start), Some(end)) => (start, end),
            _ => continue,
        };
        let ms = (finished - created).num_milliseconds().max(0);
        // The receipt records when the build actually started (admission and
        // the queue before it are not builder time). Report that gap; never
        // subtract it into an estimated builder field.
        let gap_ms = started_at
            .as_deref()
            .and_then(parse_time)
            .map(|start| (start - created).num_milliseconds().max(0));
        records.push(UsageRecord {
            record_id: attempt_id("build", &id),
            project,
            kind: "build_ms".to_string(),
            window,
            value: ms,
            pos: format!("{updated_at}|{id}"),
            sampled_at: None,
            source: Some("build".to_string()),
            gap_ms,
            builder_ms,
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
                record_id: cell_id("cpu_ms", &project, &window),
                project: project.clone(),
                kind: "cpu_ms".to_string(),
                window: window.clone(),
                value: cpu_ms.max(0),
                pos: String::new(),
                sampled_at: None,
                source: None,
                gap_ms: None,
                builder_ms: None,
            });
        }
        if kinds.contains(&"memory_bytes") {
            records.push(UsageRecord {
                record_id: cell_id("memory_bytes", &project, &window),
                project,
                kind: "memory_bytes".to_string(),
                window,
                value: mem_max.max(0),
                pos: String::new(),
                sampled_at: None,
                source: None,
                gap_ms: None,
                builder_ms: None,
            });
        }
    }
    Ok(records)
}

/// Log bytes per project-hour, summed across environments and both
/// sources (`otel` + `journal`) from the durable hourly aggregates.
/// Bounded in SQL, oldest first: the `since`/`floor` bound and the full
/// `(window, project, kind)` keyset both live in the `WHERE`, so a page
/// is the smallest `want` groups strictly past the cursor — never the
/// newest rows of the raw rings, which skipped whole windows (and
/// undercounted the survivors) once a project logged more than the row
/// cap. The kind segment matters: a cursor ending on `cpu_ms` for this
/// very (hour, project) still admits its `log_bytes` (`log_bytes` sorts
/// after), while a `requests` cursor has already passed it. An empty
/// floor binds `""`, which sorts before every real bucket and project,
/// so the same predicate serves the first page.
async fn logs_after(
    pool: &sqlx::SqlitePool,
    project: Option<&str>,
    since: &str,
    floor: &str,
    floor_project: &str,
    floor_kind: &str,
    want: usize,
) -> Result<Vec<UsageRecord>, ApiError> {
    let at = since.max(floor);
    let rows: Vec<(String, String, i64)> = if let Some(project) = project {
        sqlx::query_as(
            "SELECT app_id, bucket_hour, SUM(bytes) \
             FROM metrics.app_log_bytes_hour \
             WHERE app_id = ? AND bucket_hour >= ? \
               AND (bucket_hour > ? OR (bucket_hour = ? \
                 AND (app_id > ? OR (app_id = ? AND ? < 'log_bytes')))) \
             GROUP BY app_id, bucket_hour \
             ORDER BY bucket_hour ASC, app_id ASC LIMIT ?",
        )
        .bind(project)
        .bind(at)
        .bind(floor)
        .bind(floor)
        .bind(floor_project)
        .bind(floor_project)
        .bind(floor_kind)
        .bind(want as i64)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as(
            "SELECT app_id, bucket_hour, SUM(bytes) \
             FROM metrics.app_log_bytes_hour \
             WHERE bucket_hour >= ? \
               AND (bucket_hour > ? OR (bucket_hour = ? \
                 AND (app_id > ? OR (app_id = ? AND ? < 'log_bytes')))) \
             GROUP BY app_id, bucket_hour \
             ORDER BY bucket_hour ASC, app_id ASC LIMIT ?",
        )
        .bind(at)
        .bind(floor)
        .bind(floor)
        .bind(floor_project)
        .bind(floor_project)
        .bind(floor_kind)
        .bind(want as i64)
        .fetch_all(pool)
        .await
    }
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "usage logs read failed");
        ApiError::internal("internal error")
    })?;
    Ok(rows
        .into_iter()
        .map(|(project, window, value)| UsageRecord {
            record_id: cell_id("log_bytes", &project, &window),
            project,
            kind: "log_bytes".to_string(),
            window,
            value: value.max(0),
            pos: String::new(),
            sampled_at: None,
            source: None,
            gap_ms: None,
            builder_ms: None,
        })
        .collect())
}

/// Authoritative `d1_bytes` gauges from the durable sampler rows. Only a
/// sample whose production activation (`serving_generation` +
/// `serving_deployment_id`) and config revision still equal the app's
/// current production target is served: any activation (a deploy or
/// rollback, even with identical config bytes) or a binding/config change
/// invalidates the old sample until the next complete one lands. A missing
/// row, no routable production target, or either mismatch omits the kind
/// (unknown), never zero. The requested window still bounds how old a
/// served sample may be; its exact age is in `sampledAt`. Nothing is
/// measured here.
async fn d1_gauges(
    state: &AppState,
    project: Option<&str>,
    since: &str,
    floor: &str,
) -> Vec<UsageRecord> {
    let gauges = crate::host::d1_usage::stored_gauges(&state.pool, project).await;
    if gauges.is_empty() {
        return Vec::new();
    }
    let serving: std::collections::HashMap<String, crate::host::d1_usage::ServingId> = match project
    {
        Some(id) => match crate::host::d1_usage::serving_id(&state.pool, id).await {
            Some(found) => {
                let mut map = std::collections::HashMap::new();
                map.insert(id.to_string(), found);
                map
            }
            None => std::collections::HashMap::new(),
        },
        None => crate::host::d1_usage::serving_ids(&state.pool).await,
    };
    let apps: Vec<crate::models::App> = match project {
        Some(id) => match crate::db::get_app(&state.pool, id).await {
            Ok(Some(app)) => vec![app],
            _ => Vec::new(),
        },
        None => crate::db::list_apps(&state.pool).await.unwrap_or_default(),
    };
    let mut by_id: std::collections::HashMap<&str, &crate::models::App> =
        apps.iter().map(|app| (app.id.as_str(), app)).collect();
    let mut records = Vec::new();
    for gauge in gauges {
        if gauge.window.as_str() < since || gauge.window.as_str() < floor {
            continue;
        }
        let Some(app) = by_id.remove(gauge.app_id.as_str()) else {
            continue;
        };
        let Some(current_serving) = serving.get(&gauge.app_id) else {
            continue;
        };
        if gauge.serving_generation != current_serving.generation
            || gauge.serving_deployment_id != current_serving.deployment_id
        {
            continue;
        }
        let current = crate::host::d1_usage::current_revision(app);
        if current.as_deref() != Some(gauge.revision.as_str()) {
            continue;
        }
        records.push(UsageRecord {
            record_id: cell_id("d1_bytes", &gauge.app_id, &gauge.window),
            project: gauge.app_id,
            kind: "d1_bytes".to_string(),
            window: gauge.window,
            value: gauge.bytes.max(0),
            pos: String::new(),
            sampled_at: Some(gauge.sampled_at),
            source: None,
            gap_ms: None,
            builder_ms: None,
        });
    }
    records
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
                record_id: cell_id("r2_bytes", &app.id, &window),
                project: app.id.clone(),
                kind: "r2_bytes".to_string(),
                window: window.clone(),
                value: r2,
                pos: String::new(),
                sampled_at: None,
                source: None,
                gap_ms: None,
                builder_ms: None,
            });
        }
        if kinds.contains(&"durable_bytes") {
            records.push(UsageRecord {
                record_id: cell_id("durable_bytes", &app.id, &window),
                project: app.id.clone(),
                kind: "durable_bytes".to_string(),
                window: window.clone(),
                value: d1,
                pos: String::new(),
                sampled_at: None,
                source: None,
                gap_ms: None,
                builder_ms: None,
            });
        }
    }
    records
}

/// Per-project Void CAS inventory gauges (last GC listing cycle).
async fn void_cas_gauges(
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
    let rows: Vec<(String, i64, i64)> = match project {
        Some(id) => {
            sqlx::query_as(
                "SELECT project_id, blobs, bytes FROM void_cas_usage WHERE project_id = ?",
            )
            .bind(id)
            .fetch_all(&state.pool)
            .await
        }
        None => {
            sqlx::query_as("SELECT project_id, blobs, bytes FROM void_cas_usage")
                .fetch_all(&state.pool)
                .await
        }
    }
    .unwrap_or_default();
    let mut records = Vec::new();
    for (project, blobs, bytes) in rows {
        if kinds.contains(&"void_cas_bytes") {
            records.push(UsageRecord {
                record_id: cell_id("void_cas_bytes", &project, &window),
                project: project.clone(),
                kind: "void_cas_bytes".to_string(),
                window: window.clone(),
                value: bytes.max(0),
                pos: String::new(),
                sampled_at: None,
                source: None,
                gap_ms: None,
                builder_ms: None,
            });
        }
        if kinds.contains(&"void_cas_blobs") {
            records.push(UsageRecord {
                record_id: cell_id("void_cas_blobs", &project, &window),
                project,
                kind: "void_cas_blobs".to_string(),
                window: window.clone(),
                value: blobs.max(0),
                pos: String::new(),
                sampled_at: None,
                source: None,
                gap_ms: None,
                builder_ms: None,
            });
        }
    }
    records
}

/// Void CAS GC deletions per project-hour. Keyset-bounded by
/// `(bucket_hour, project_id)` past the cursor row so many project-hours with
/// two records each cannot livelock past the first `want` rows. The row bound
/// is inclusive only when the cursor sits on a row that still has a selected
/// record after `cursor_kind`; otherwise strictly past it.
#[allow(clippy::too_many_arguments)]
async fn void_cas_gc_after(
    pool: &sqlx::SqlitePool,
    project: Option<&str>,
    since: &str,
    cursor_window: &str,
    cursor_project: &str,
    cursor_kind: &str,
    kinds: &[&str],
    want: usize,
) -> Result<Vec<UsageRecord>, ApiError> {
    let at = since.max(cursor_window);
    let include_cursor_row = cursor_kind.is_empty() || kinds.iter().any(|k| *k > cursor_kind);
    let project_cmp = if include_cursor_row { ">=" } else { ">" };
    let sql = format!(
        "SELECT project_id, bucket_hour, blobs, bytes FROM void_cas_gc_hour \
         WHERE bucket_hour >= ? \
           AND (bucket_hour > ? OR (bucket_hour = ? AND project_id {project_cmp} ?)) \
           {project_filter} \
         ORDER BY bucket_hour ASC, project_id ASC LIMIT ?",
        project_filter = if project.is_some() {
            "AND project_id = ?"
        } else {
            ""
        }
    );
    let mut query = sqlx::query_as::<_, (String, String, i64, i64)>(sqlx::AssertSqlSafe(sql))
        .bind(at)
        .bind(cursor_window)
        .bind(cursor_window)
        .bind(cursor_project);
    if let Some(project) = project {
        query = query.bind(project);
    }
    let rows = query.bind(want as i64).fetch_all(pool).await.map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "usage void CAS GC read failed");
        ApiError::internal("internal error")
    })?;
    let mut records = Vec::with_capacity(rows.len() * 2);
    for (project, window, blobs, bytes) in rows {
        if kinds.contains(&"void_cas_gc_blobs") {
            records.push(UsageRecord {
                record_id: cell_id("void_cas_gc_blobs", &project, &window),
                project: project.clone(),
                kind: "void_cas_gc_blobs".to_string(),
                window: window.clone(),
                value: blobs.max(0),
                pos: String::new(),
                sampled_at: None,
                source: None,
                gap_ms: None,
                builder_ms: None,
            });
        }
        if kinds.contains(&"void_cas_gc_bytes") {
            records.push(UsageRecord {
                record_id: cell_id("void_cas_gc_bytes", &project, &window),
                project,
                kind: "void_cas_gc_bytes".to_string(),
                window,
                value: bytes.max(0),
                pos: String::new(),
                sampled_at: None,
                source: None,
                gap_ms: None,
                builder_ms: None,
            });
        }
    }
    Ok(records)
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
    path = "/api/v1/usage",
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

    /// `minutes` before now, truncated to the minute. Fixtures seeded from it
    /// stay inside the default 24 h `since` no matter when the suite runs.
    fn minutes_ago(minutes: i64) -> chrono::DateTime<chrono::Utc> {
        let then = chrono::Utc::now() - chrono::Duration::minutes(minutes);
        chrono::DateTime::from_timestamp(then.timestamp() - then.timestamp().rem_euclid(60), 0)
            .expect("a valid UTC instant")
    }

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
            record_id: cell_id("requests", "abc", "2026-12-09T07:42:00Z"),
            project: "abc".to_string(),
            kind: "requests".to_string(),
            window: "2026-12-09T07:42:00Z".to_string(),
            value: 3,
            pos: String::new(),
            sampled_at: None,
            source: None,
            gap_ms: None,
            builder_ms: None,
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
            record_id: attempt_id("deploy", "def"),
            project: "abc".to_string(),
            kind: "build_ms".to_string(),
            window: "2026-12-09T07:42:00Z".to_string(),
            value: 9,
            pos: "2026-12-09T07:42:11Z|def".to_string(),
            sampled_at: None,
            source: Some("deploy".to_string()),
            gap_ms: None,
            builder_ms: None,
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

        let (status, _) = http(&h, "/api/v1/usage", None).await;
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
        let (status, _) = http(&h, "/api/v1/usage", Some(&bearer)).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);

        // Unknown kinds are 400, never silently empty.
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let (status, _) = http(&h, "/api/v1/usage?kind=bogus", Some(&service)).await;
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
        let fmt = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%dT%H:%M:00Z").to_string();
        let first = minutes_ago(10);
        let first_window = fmt(first);
        let window = fmt(first + chrono::Duration::minutes(1));
        for (window, requests) in [(first_window.clone(), 11_i64), (window.clone(), 17_i64)] {
            sqlx::query("INSERT INTO edge_minute (app_id, minute_ts, requests) VALUES (?, ?, ?)")
                .bind(&app.id)
                .bind(window)
                .bind(requests)
                .execute(&h.state.pool)
                .await
                .expect("seed minute");
        }
        let (status, page) = http(
            &h,
            &format!("/api/v1/usage?project={}&kind=requests&limit=1", app.id),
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
            Some(first_window.as_str())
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
            &format!(
                "/api/v1/usage?project={}&kind=requests&cursor={cursor}",
                app.id
            ),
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
            Some(window.as_str())
        );
        assert_eq!(second[0].get("value").and_then(|v| v.as_i64()), Some(17));
        assert!(
            next.get("nextCursor").is_none(),
            "last page carries no cursor"
        );
        // Unknown projects read as empty pages, never errors.
        let (status, empty) = http(
            &h,
            "/api/v1/usage?project=nope&kind=requests",
            Some(&service),
        )
        .await;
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
            &format!("/api/v1/usage?project={}&kind=build_ms", app.id),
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
        let base = minutes_ago(30);
        let at = |secs: i64| {
            (base + chrono::Duration::seconds(secs))
                .format("%Y-%m-%dT%H:%M:%S.000Z")
                .to_string()
        };
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind("abc")
        .bind("success")
        .bind(at(0))
        .bind(at(11))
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
        .bind(at(1))
        .bind(at(31))
        .bind(at(31))
        .execute(&h.state.pool)
        .await
        .expect("seed build check");
        let mut cursor: Option<String> = None;
        let mut windows = Vec::new();
        for _ in 0..3 {
            let uri = match &cursor {
                Some(cursor) => format!(
                    "/api/v1/usage?project={}&kind=build_ms&limit=1&cursor={cursor}",
                    app.id
                ),
                None => format!("/api/v1/usage?project={}&kind=build_ms&limit=1", app.id),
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
                None => format!("/api/v1/usage?project={}&kind=build_ms&limit=2", app.id),
                Some(c) => format!(
                    "/api/v1/usage?project={}&kind=build_ms&limit=2&cursor={c}",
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
        let hour_start = now - now.rem_euclid(3_600_000_000);
        // Seed through the ingest writer: raw ring inserts bypass the
        // durable aggregates the feed now reads.
        crate::db::replace_app_logs(
            &h.state.pool,
            &app.id,
            "",
            hour_start,
            hour_start + 3_600_000_000,
            &[(now, "hello".to_string())],
        )
        .await
        .expect("seed log");
        let (status, page) = http(
            &h,
            &format!("/api/v1/usage?project={}&kind=cpu_ms", app.id),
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
                "/api/v1/usage?project={}&kind=cpu_ms&since=2026-01-01T00:00:00Z",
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
            &format!("/api/v1/usage?project={}&kind=log_bytes", app.id),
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

    /// `log_bytes` counts UTF-8 bytes from BOTH sources (OTel ring and the
    /// fleet journal, prod and env scopes) into one project-hour, and the
    /// total survives the raw rings being pruned past retention.
    #[tokio::test]
    async fn usage_log_bytes_both_sources_utf8_and_prune_survival() {
        use crate::db::log_journal::{insert_lines, LogStream, NewLogLine};
        let h = Harness::new().await;
        let app = h.seed_app("usage-logsrc").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let now = chrono::Utc::now().timestamp_micros();
        let hour_us = 3_600_000_000_i64;
        let h0 = now - now.rem_euclid(hour_us) - 2 * hour_us;
        let bucket = chrono::DateTime::from_timestamp_micros(h0)
            .expect("valid")
            .format("%Y-%m-%dT%H:00:00Z")
            .to_string();
        let otel_prod = "héllo→";
        let otel_env = "env-line";
        let journal_prod = "boot ✓";
        let journal_env = "panic→×";
        crate::db::replace_app_logs(
            &h.state.pool,
            &app.id,
            "",
            h0,
            h0 + hour_us,
            &[(h0 + 1_000, otel_prod.to_string())],
        )
        .await
        .expect("seed otel prod");
        crate::db::replace_app_logs(
            &h.state.pool,
            &app.id,
            "env-1",
            h0,
            h0 + hour_us,
            &[(h0 + 1_500, otel_env.to_string())],
        )
        .await
        .expect("seed otel env");
        insert_lines(
            &h.state.pool,
            &app.id,
            "",
            &[NewLogLine {
                ts_us: h0 + 2_000,
                stream: LogStream::Stdout,
                body: journal_prod.to_string(),
            }],
        )
        .await
        .expect("seed journal prod");
        insert_lines(
            &h.state.pool,
            &app.id,
            "env-1",
            &[NewLogLine {
                ts_us: h0 + 3_000,
                stream: LogStream::Stderr,
                body: journal_env.to_string(),
            }],
        )
        .await
        .expect("seed journal env");
        let expected =
            (otel_prod.len() + otel_env.len() + journal_prod.len() + journal_env.len()) as i64;
        let uri = format!(
            "/api/v1/usage?project={}&kind=log_bytes&since={bucket}",
            app.id
        );
        let (status, page) = http(&h, &uri, Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1, "one project-hour across sources and envs");
        assert_eq!(
            records[0].get("window").and_then(|v| v.as_str()),
            Some(bucket.as_str())
        );
        assert_eq!(
            records[0].get("value").and_then(|v| v.as_i64()),
            Some(expected),
            "UTF-8 bytes, not characters"
        );
        // Retention prunes both raw rings (the journal writer-side bound
        // and the OTel tick prune); the durable totals must not move.
        for env in ["", "env-1"] {
            crate::db::prune_app_logs(&h.state.pool, &app.id, env, now, 2_000)
                .await
                .expect("prune otel ring");
            crate::db::log_journal::prune_scope(&h.state.pool, &app.id, env, now, 0)
                .await
                .expect("prune journal");
        }
        let (status, page) = http(&h, &uri, Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let records = page
            .get("records")
            .and_then(|v| v.as_array())
            .expect("records");
        assert_eq!(records.len(), 1, "the hour still reports after ring prune");
        assert_eq!(
            records[0].get("value").and_then(|v| v.as_i64()),
            Some(expected)
        );
        h.finish().await;
    }

    /// Paging `log_bytes` walks oldest first across projects and hours with
    /// every group exactly once — the old newest-first row cap dropped the
    /// oldest windows entirely once the newest hour held enough lines.
    #[tokio::test]
    async fn usage_log_bytes_walk_oldest_first_exact() {
        use crate::db::log_journal::{insert_lines, LogStream, NewLogLine};
        let h = Harness::new().await;
        let app_a = h.seed_app("usage-log-a").await;
        let app_b = h.seed_app("usage-log-b").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let now = chrono::Utc::now().timestamp_micros();
        let hour_us = 3_600_000_000_i64;
        let h0 = now - now.rem_euclid(hour_us) - 3 * hour_us;
        let bucket = |off: i64| {
            chrono::DateTime::from_timestamp_micros(h0 + off * hour_us)
                .expect("valid")
                .format("%Y-%m-%dT%H:00:00Z")
                .to_string()
        };
        let mut expected: Vec<(String, String, i64)> = Vec::new();
        for (app, tag) in [(&app_a, 0_i64), (&app_b, 100)] {
            for idx in 0..3_i64 {
                let body = "x".repeat((10 * (idx + 1) + tag) as usize);
                let mut value = body.len() as i64;
                let mut lines = vec![NewLogLine {
                    ts_us: h0 + idx * hour_us + 1_234,
                    stream: LogStream::Stdout,
                    body,
                }];
                if app.id == app_a.id && idx == 2 {
                    // Enough newest-hour lines to blow the old row cap.
                    for i in 0..250_i64 {
                        lines.push(NewLogLine {
                            ts_us: h0 + idx * hour_us + 2_000 + i,
                            stream: LogStream::Stderr,
                            body: "y".to_string(),
                        });
                        value += 1;
                    }
                }
                insert_lines(&h.state.pool, &app.id, "", &lines)
                    .await
                    .expect("seed journal");
                expected.push((bucket(idx), app.id.clone(), value));
            }
        }
        expected.sort();
        let since = bucket(0);
        let mut seen: Vec<(String, String, i64)> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..10 {
            let uri = match &cursor {
                None => format!("/api/v1/usage?kind=log_bytes&limit=2&since={since}"),
                Some(c) => format!("/api/v1/usage?kind=log_bytes&limit=2&since={since}&cursor={c}"),
            };
            let (status, page) = http(&h, &uri, Some(&service)).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            for record in page
                .get("records")
                .and_then(|v| v.as_array())
                .expect("records")
            {
                seen.push((
                    record
                        .get("window")
                        .and_then(|v| v.as_str())
                        .expect("window")
                        .to_string(),
                    record
                        .get("project")
                        .and_then(|v| v.as_str())
                        .expect("project")
                        .to_string(),
                    record.get("value").and_then(|v| v.as_i64()).expect("value"),
                ));
            }
            cursor = page
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(
            seen, expected,
            "every project-hour exactly once, oldest first"
        );
        assert!(cursor.is_none(), "the walk terminates");
        h.finish().await;
    }
    /// The schema-303 builder measurement rides the existing `build_ms`
    /// attempt record: a stored positive (including a failed attempt) and a
    /// stored zero both surface as `builderMs`, an unmeasured receipt omits
    /// the field, and an in-flight attempt never reports. Deploy and
    /// build-check rows share one completion minute, so walking `limit=2`
    /// also proves the stable IDs and the resume cursor across both tables.
    #[tokio::test]
    async fn build_attempts_report_measured_builder_ms() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-builder-field").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let base = minutes_ago(25);
        let at = |secs: i64| {
            (base + chrono::Duration::seconds(secs))
                .format("%Y-%m-%dT%H:%M:%S.000Z")
                .to_string()
        };
        let since = (base - chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:00Z")
            .to_string();
        let mut ids = Vec::new();
        for (sha, status, created, updated, stage) in [
            ("zero", "success", 0, 10, Some(0_i64)),
            ("positive", "failed", 2, 20, Some(1_234_i64)),
            ("unknown", "success", 3, 30, None),
        ] {
            let id = new_id();
            ids.push(id.clone());
            sqlx::query(
                "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at, build_stage_ms) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(&app.id)
            .bind(sha)
            .bind(status)
            .bind(at(created))
            .bind(at(updated))
            .bind(stage)
            .execute(&h.state.pool)
            .await
            .expect("seed deploy");
        }
        // A non-terminal row is not an attempt; it never reports, measured or
        // not.
        sqlx::query(
            "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at, build_stage_ms) \
             VALUES (?, ?, 'running', 'building', ?, ?, 999)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind(at(4))
        .bind(at(40))
        .execute(&h.state.pool)
        .await
        .expect("seed in-flight deploy");
        let check = new_id();
        ids.push(check.clone());
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, \
              created_at, updated_at, started_at, finished_at, build_stage_ms) \
             VALUES (?, ?, 'refs/drafts/d1', 'check', '', 'success', '', 0, ?, ?, ?, ?, 777)",
        )
        .bind(&check)
        .bind(&app.id)
        .bind(at(5))
        .bind(at(50))
        .bind(at(6))
        .bind(at(50))
        .execute(&h.state.pool)
        .await
        .expect("seed build check");
        // Each page records the cursor that produced it, so a re-fetch can
        // prove the same rows resume under the same IDs.
        let mut pages: Vec<(Option<String>, Vec<serde_json::Value>)> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..4 {
            let uri = match &cursor {
                Some(c) => format!(
                    "/api/v1/usage?project={}&kind=build_ms&limit=2&since={since}&cursor={c}",
                    app.id
                ),
                None => format!(
                    "/api/v1/usage?project={}&kind=build_ms&limit=2&since={since}",
                    app.id
                ),
            };
            let (status, page) = http(&h, &uri, Some(&service)).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            assert_eq!(page["feedVersion"], 3);
            let records: Vec<serde_json::Value> =
                page["records"].as_array().expect("records").to_vec();
            if records.is_empty() {
                break;
            }
            let terminal = page.get("nextCursor").is_none();
            pages.push((cursor.clone(), records));
            cursor = page["nextCursor"].as_str().map(str::to_string);
            if terminal {
                break;
            }
        }
        assert_eq!(pages.len(), 2, "four attempts, two per page");
        let mut record_by_id = std::collections::HashMap::new();
        for (_, records) in &pages {
            for record in records {
                let rid = record["recordId"].as_str().expect("recordId").to_string();
                assert!(
                    record_by_id.insert(rid.clone(), record.clone()).is_none(),
                    "duplicate {rid}"
                );
            }
        }
        assert_eq!(record_by_id.len(), 4, "in-flight attempt stays hidden");
        let zero = record_by_id
            .get(&format!("build_ms:deploy:{}", ids[0]))
            .expect("zero-stage attempt");
        assert_eq!(zero["builderMs"], 0, "a measured zero is real");
        assert_eq!(zero["value"], 10_000, "value stays wall clock");
        let failed = record_by_id
            .get(&format!("build_ms:deploy:{}", ids[1]))
            .expect("failed attempt is still metered");
        assert_eq!(failed["builderMs"], 1_234);
        assert_eq!(failed["value"], 18_000);
        assert_eq!(failed["source"], "deploy");
        let unknown = record_by_id
            .get(&format!("build_ms:deploy:{}", ids[2]))
            .expect("unmeasured attempt");
        assert!(
            unknown.get("builderMs").is_none(),
            "NULL is unknown, omitted, never estimated"
        );
        let check = record_by_id
            .get(&format!("build_ms:build:{}", ids[3]))
            .expect("measured build check");
        assert_eq!(check["builderMs"], 777);
        assert_eq!(check["gapMs"], 1_000);
        assert_eq!(check["source"], "build");
        assert!(
            record_by_id.values().all(|r| r["value"] != 999),
            "a non-terminal row's stored stage never leaks"
        );
        // The old page cursor still resumes: fetching page 2 again with the
        // exact `nextCursor` page 1 returned yields the same rows and IDs.
        let page2_cursor = pages[1].0.as_deref();
        let (status, again) = http(
            &h,
            &format!(
                "/api/v1/usage?project={}&kind=build_ms&limit=2&since={since}&cursor={}",
                app.id,
                page2_cursor.expect("page 2 was reached through nextCursor")
            ),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let again_ids: Vec<String> = again["records"]
            .as_array()
            .expect("records")
            .iter()
            .map(|r| r["recordId"].as_str().expect("recordId").to_string())
            .collect();
        assert_eq!(
            again_ids,
            vec![
                format!("build_ms:deploy:{}", ids[2]),
                format!("build_ms:build:{}", ids[3])
            ],
            "resume keeps the stable attempt IDs"
        );
        h.finish().await;
    }

    // --- authoritative d1_bytes meter (background sampler) -----------------

    fn fake_cello(tag: &str) -> (crate::testutil::TempDir, String) {
        let dir = crate::testutil::TempDir::new(&format!("noite-d1-size-{tag}"));
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake-cello-d1-size.sh");
        std::os::unix::fs::symlink(&fixture, dir.path().join("cello")).expect("symlink fake");
        let bin = dir.path().join("cello").to_string_lossy().into_owned();
        (dir, bin)
    }

    async fn harness_with_fake(tag: &str) -> (Harness, crate::testutil::TempDir) {
        let (dir, bin) = fake_cello(tag);
        let h = Harness::with_config(|cfg| {
            cfg.cello_bin = bin;
            // The sampler only ever uses store credentials; a root single
            // install issues them without an IAM round trip.
            cfg.credentials = crate::host::credentials::Credentials::Root {
                reason: "test".into(),
            };
        })
        .await;
        (h, dir)
    }

    async fn serving_app(h: &Harness, slug: &str, databases: &[&str]) -> crate::models::App {
        let app = h.seed_app(slug).await;
        let list: Vec<serde_json::Value> = databases
            .iter()
            .map(|name| serde_json::json!({"binding": "DB", "database_name": name}))
            .collect();
        let config = serde_json::json!({"name": slug, "d1_databases": list}).to_string();
        crate::db::set_deployed_config(&h.state.pool, &app.id, Some(&config))
            .await
            .expect("config");
        sqlx::query("UPDATE app SET status = 'running', desired_state = 'running' WHERE id = ?")
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .expect("running");
        activate_serving(h, &app.id, 1).await;
        crate::db::get_app(&h.state.pool, &app.id)
            .await
            .expect("db")
            .expect("app")
    }

    /// Commit a production serving activation (generation + deployment) for
    /// an app. The config bytes are untouched, so a second activation is the
    /// identical-config deploy/rollback the feed must treat as unknown.
    async fn activate_serving(h: &Harness, app_id: &str, generation: i64) -> String {
        let now = now_iso();
        let deployment = new_id();
        sqlx::query(
            "INSERT INTO deployment_target \
             (id, app_id, kind, source_ref, current_generation, serving_sha, \
              serving_deployment_id, created_at, updated_at) \
             VALUES (?, ?, 'production', 'production', ?, ?, ?, ?, ?) \
             ON CONFLICT(app_id, source_ref) DO UPDATE SET \
             current_generation = excluded.current_generation, \
             serving_sha = excluded.serving_sha, \
             serving_deployment_id = excluded.serving_deployment_id, \
             updated_at = excluded.updated_at",
        )
        .bind(new_id())
        .bind(app_id)
        .bind(generation)
        .bind(format!("sha-{generation}"))
        .bind(&deployment)
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .expect("target");
        let target: String = sqlx::query_scalar(
            "SELECT id FROM deployment_target WHERE app_id = ? AND source_ref = 'production'",
        )
        .bind(app_id)
        .fetch_one(&h.state.pool)
        .await
        .expect("target id");
        sqlx::query(
            "INSERT INTO target_deployment \
             (id, target_id, generation, sha, intent, status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'deploy', 'serving', ?, ?)",
        )
        .bind(&deployment)
        .bind(&target)
        .bind(generation)
        .bind(format!("sha-{generation}"))
        .bind(&now)
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .expect("activation");
        target
    }

    async fn d1_records(h: &Harness, token: &str, app_id: &str) -> serde_json::Value {
        let (status, page) = http(
            h,
            &format!("/api/v1/usage?project={app_id}&kind=d1_bytes"),
            Some(token),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        page
    }

    /// Cello's explicit never-materialized zero is the only zero; a config
    /// change invalidates the old sample (unknown until remeasured); a
    /// partial measurement keeps the previous complete row.
    #[tokio::test]
    async fn d1_gauge_explicit_zero_revision_and_partial() {
        let (h, fx) = harness_with_fake("zero").await;
        let app = serving_app(&h, "d1-zero", &["main"]).await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        std::fs::write(
            fx.path().join("size-main.json"),
            r#"{"version":1,"bytes":0,"materialized":false}"#,
        )
        .unwrap();
        let report = crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!((report.sampled, report.omitted), (1, 0));
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["feedVersion"], 3);
        let records = page["records"].as_array().expect("records");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["kind"], "d1_bytes");
        assert_eq!(records[0]["value"], 0, "explicit unused zero");
        assert!(records[0]["sampledAt"].as_str().is_some());
        assert!(records[0]["recordId"]
            .as_str()
            .is_some_and(|id| id.starts_with("d1_bytes:")));
        assert!(records[0]["window"].as_str().is_some());
        assert!(
            page["resumeCursor"].as_str().is_some(),
            "final page resumes"
        );
        assert!(
            page.get("nextCursor").is_none(),
            "final page has no next cursor"
        );

        // The serving config now declares another database: the stored sample
        // belongs to the old revision and is not served.
        let grown = serde_json::json!({
            "name": "d1-zero",
            "d1_databases": [
                {"binding": "DB", "database_name": "main"},
                {"binding": "EXTRA", "database_name": "extra"}
            ]
        })
        .to_string();
        crate::db::set_deployed_config(&h.state.pool, &app.id, Some(&grown))
            .await
            .unwrap();
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(
            page["records"].as_array().map(Vec::len),
            Some(0),
            "stale revision is unknown, never the old total"
        );

        // A complete remeasurement sums the zero and the measured database.
        let report = crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!(report.sampled, 1);
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"][0]["value"], 4096);

        // One failing database omits the whole new sample; the previous
        // complete 4096 stays served.
        std::fs::write(fx.path().join("size-extra.fail"), "boom").unwrap();
        std::fs::write(
            fx.path().join("size-main.json"),
            r#"{"version":1,"bytes":8192,"materialized":true}"#,
        )
        .unwrap();
        let report = crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!((report.sampled, report.omitted), (0, 1));
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"][0]["value"], 4096, "no partial total");
        h.finish().await;
    }

    /// A measured database can shrink (delete/vacuum): the gauge reports the
    /// new lower total, and a fresh router over the same database (a restart)
    /// still serves the durable row without measuring.
    #[tokio::test]
    async fn d1_gauge_correction_downward_and_restart() {
        let (h, fx) = harness_with_fake("shrink").await;
        let app = serving_app(&h, "d1-shrink", &["main"]).await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        std::fs::write(
            fx.path().join("size-main.json"),
            r#"{"version":1,"bytes":8192,"materialized":true}"#,
        )
        .unwrap();
        crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"][0]["value"], 8192);

        std::fs::write(
            fx.path().join("size-main.json"),
            r#"{"version":1,"bytes":4096,"materialized":true}"#,
        )
        .unwrap();
        crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"][0]["value"], 4096, "downward correction");

        // Restart: a new router over the same pool serves the durable row;
        // no sampler ran between the two reads.
        let restarted = crate::api::router::router_for_tests(h.state.clone());
        let request = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/api/v1/usage?project={}&kind=d1_bytes", app.id))
            .header("authorization", format!("Bearer {token}"))
            .body(axum::body::Body::empty())
            .expect("request");
        let res = tower::ServiceExt::oneshot(restarted, request)
            .await
            .expect("router");
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let page: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["records"][0]["value"], 4096);
        h.finish().await;
    }

    /// An identical-config deploy/rollback activates a new production
    /// generation: the stored sample no longer certifies until it is
    /// remeasured, and removing the only production target makes it unknown.
    #[tokio::test]
    async fn d1_gauge_activation_change_is_unknown_until_remeasured() {
        let (h, _fx) = harness_with_fake("activation").await;
        let app = serving_app(&h, "d1-activation", &["main"]).await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"][0]["value"], 4096);

        // Same config bytes, new activation (a code-only deploy or a
        // rollback): the previous sample must not certify the new generation.
        activate_serving(&h, &app.id, 2).await;
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(
            page["records"].as_array().map(Vec::len),
            Some(0),
            "identical-config activation invalidates the old sample"
        );

        // A fresh complete sample under the new activation serves again.
        crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(page["records"].as_array().map(Vec::len), Some(1));

        // No production target at all: unknown, even with a stored row.
        sqlx::query("DELETE FROM deployment_target WHERE app_id = ?")
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .expect("delete target");
        let page = d1_records(&h, &token, &app.id).await;
        assert_eq!(
            page["records"].as_array().map(Vec::len),
            Some(0),
            "no production target is unknown"
        );
        h.finish().await;
    }

    /// A failing project's attempt key moves behind a successful project's,
    /// so the next tick starts with the healthy one: one slow/failing
    /// inventory cannot pin the head of the queue.
    #[tokio::test]
    async fn d1_tick_advances_failed_attempts_behind_healthy_projects() {
        let (h, fx) = harness_with_fake("fair").await;
        let a = serving_app(&h, "d1-fair-a", &["a"]).await;
        let b = serving_app(&h, "d1-fair-b", &["b"]).await;
        std::fs::write(fx.path().join("size-a.fail"), "boom").unwrap();
        let _ = std::fs::write(
            fx.path().join("size-b.json"),
            r#"{"version":1,"bytes":4096,"materialized":true}"#,
        );
        let first = crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!((first.sampled, first.omitted), (1, 1));
        let next = |id: String| {
            let pool = h.state.pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT next_attempt_at FROM d1_usage_attempt WHERE app_id = ?",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("attempt key")
            }
        };
        let (a_next, b_next) = tokio::join!(next(a.id.clone()), next(b.id.clone()));
        assert!(
            a_next > b_next,
            "a failed attempt backs off past the healthy project"
        );

        // Clear the fake's argv log; the next tick must attempt the healthy
        // project first despite the first tick's ordering.
        let log = fx.path().join("argv.log");
        std::fs::write(&log, "").unwrap();
        crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        let argv = std::fs::read_to_string(&log).unwrap();
        let first_line = argv.lines().next().expect("one size call");
        assert!(
            first_line.contains("d1 size b"),
            "healthy project samples first: {argv}"
        );
        h.finish().await;
    }

    /// The gauge pages with every other kind exactly once, the final page
    /// carries a resume cursor, and resuming from it reads nothing again.
    #[tokio::test]
    async fn d1_gauge_pages_and_final_resume_cursor() {
        let (h, _fx) = harness_with_fake("pages").await;
        let _a = serving_app(&h, "d1-pages-a", &["main"]).await;
        let _b = serving_app(&h, "d1-pages-b", &["main"]).await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let report = crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!(report.sampled, 2);
        let mut cursor: Option<String> = None;
        let mut seen: Vec<String> = Vec::new();
        let mut final_resume: Option<String> = None;
        for _ in 0..4 {
            let uri = match &cursor {
                Some(c) => format!("/api/v1/usage?kind=d1_bytes&limit=1&cursor={c}"),
                None => {
                    "/api/v1/usage?kind=d1_bytes&limit=1&since=2026-12-01T00:00:00Z".to_string()
                }
            };
            let (status, page) = http(&h, &uri, Some(&token)).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            assert_eq!(page["feedVersion"], 3);
            let records = page["records"].as_array().expect("records");
            if records.is_empty() {
                assert!(page.get("resumeCursor").is_none());
                assert!(page.get("nextCursor").is_none());
                break;
            }
            for record in records {
                assert_eq!(record["kind"], "d1_bytes");
                seen.push(format!(
                    "{}|{}",
                    record["window"].as_str().unwrap(),
                    record["project"].as_str().unwrap()
                ));
            }
            assert!(page["resumeCursor"].as_str().is_some());
            final_resume = page["resumeCursor"].as_str().map(str::to_string);
            cursor = page["nextCursor"].as_str().map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 2, "two gauges, each exactly once");
        // Resuming past the final page is empty, never a re-read.
        let (status, page) = http(
            &h,
            &format!(
                "/api/v1/usage?kind=d1_bytes&limit=1&since=2026-12-01T00:00:00Z&cursor={}",
                final_resume.expect("final resume")
            ),
            Some(&token),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(page["records"].as_array().map(Vec::len), Some(0));
        h.finish().await;
    }

    /// Two terminal deploys in one minute stay distinct on the wire through
    /// `recordId`; the final page's `resumeCursor` resumes past both builds.
    #[tokio::test]
    async fn build_records_have_stable_ids_and_final_resume_cursor() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-build-ids").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let mut ids = Vec::new();
        for (i, value) in [11_i64, 30_i64].into_iter().enumerate() {
            let id = new_id();
            ids.push(id.clone());
            sqlx::query(
                "INSERT INTO deploy (id, app_id, sha, status, created_at, updated_at) \
                 VALUES (?, ?, ?, 'success', ?, ?)",
            )
            .bind(&id)
            .bind(&app.id)
            .bind(format!("sha{i}"))
            .bind("2026-12-09T07:40:00.000Z")
            .bind(format!("2026-12-09T07:40:{:02}.000Z", 11 + i))
            .execute(&h.state.pool)
            .await
            .expect("seed deploy");
            let _ = value;
        }
        let uri = |cursor: Option<&str>| {
            match cursor {
            Some(c) => format!(
                "/api/v1/usage?project={}&kind=build_ms&limit=1&since=2026-12-09T00:00:00Z&cursor={c}",
                app.id
            ),
            None => format!(
                "/api/v1/usage?project={}&kind=build_ms&limit=1&since=2026-12-09T00:00:00Z",
                app.id
            ),
        }
        };
        let (status, first) = http(&h, &uri(None), Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(first["feedVersion"], 3);
        let first_records = first["records"].as_array().expect("records");
        assert_eq!(first_records.len(), 1);
        let first_id = first_records[0]["recordId"].as_str().expect("recordId");
        assert!(first_id.starts_with("build_ms:deploy:"), "{first_id}");
        assert!(first["nextCursor"].as_str().is_some());
        assert!(first["resumeCursor"].as_str().is_some());

        let (status, second) = http(&h, &uri(first["nextCursor"].as_str()), Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let second_records = second["records"].as_array().expect("records");
        assert_eq!(second_records.len(), 1, "both builds surface");
        let second_id = second_records[0]["recordId"].as_str().expect("recordId");
        assert_ne!(first_id, second_id, "same minute, distinct attempts");
        assert!(second.get("nextCursor").is_none(), "final page");
        let resume = second["resumeCursor"]
            .as_str()
            .expect("final resume cursor");

        let (status, third) = http(&h, &uri(Some(resume)), Some(&service)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(third["records"].as_array().map(Vec::len), Some(0));
        assert!(third.get("nextCursor").is_none());
        assert!(third.get("resumeCursor").is_none());
        h.finish().await;
    }

    /// A build-check receipt reports its source and the known pre-build queue
    /// gap; the value stays admission-to-terminal wall clock.
    #[tokio::test]
    async fn build_check_reports_source_and_gap() {
        let h = Harness::new().await;
        let app = h.seed_app("usage-build-gap").await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let base = minutes_ago(20);
        let at = |secs: i64| {
            (base + chrono::Duration::seconds(secs))
                .format("%Y-%m-%dT%H:%M:%S.000Z")
                .to_string()
        };
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, \
              created_at, updated_at, started_at, finished_at) \
             VALUES (?, ?, 'refs/drafts/d1', 'def', '', 'success', '', 0, ?, ?, ?, ?)",
        )
        .bind(new_id())
        .bind(&app.id)
        .bind(at(0))
        .bind(at(120))
        .bind(at(30))
        .bind(at(90))
        .execute(&h.state.pool)
        .await
        .expect("seed build");
        let (status, page) = http(
            &h,
            &format!("/api/v1/usage?project={}&kind=build_ms", app.id),
            Some(&service),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let record = &page["records"][0];
        assert_eq!(record["source"], "build");
        assert_eq!(record["value"], 120_000, "admission to terminal");
        assert_eq!(record["gapMs"], 30_000, "pre-build queue");
        assert!(record["recordId"]
            .as_str()
            .is_some_and(|id| id.starts_with("build_ms:build:")));
        h.finish().await;
    }

    /// The tick clamps the number of projects it measures; credentials stay in
    /// the child environment (never argv) and never reach the stored sample
    /// or the wire, even if a command echoes them on stdout.
    #[tokio::test]
    async fn d1_tick_is_bounded_and_never_exposes_credentials() {
        let (dir, bin) = fake_cello("bounded");
        const SECRET: &str = "d1-usage-super-secret-value";
        let h = Harness::with_config(|cfg| {
            cfg.cello_bin = bin;
            cfg.aws_secret_access_key = SECRET.into();
            cfg.credentials = crate::host::credentials::Credentials::Root {
                reason: "test".into(),
            };
        })
        .await;
        let (_, token) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let mut first = None;
        for i in 0..12 {
            let app = serving_app(&h, &format!("d1-cap-{i}"), &["main"]).await;
            first.get_or_insert(app);
        }
        std::fs::write(dir.path().join("leak-env"), "1").unwrap();
        let report = crate::host::d1_usage::sample_tick(&h.state.pool, &h.state.config).await;
        assert_eq!(report.considered, 8, "tick cap");
        assert_eq!(report.sampled, 8);
        let argv = std::fs::read_to_string(dir.path().join("argv.log")).expect("argv log");
        let invocations = argv.lines().filter(|line| line.contains("d1 size")).count();
        assert_eq!(invocations, 8, "one size call per measured project");
        assert!(
            !argv.contains(SECRET),
            "credentials travel via env, never argv"
        );
        let stored: String = sqlx::query_scalar("SELECT samples FROM d1_usage LIMIT 1")
            .fetch_one(&h.state.pool)
            .await
            .expect("stored samples");
        assert!(!stored.contains(SECRET));
        let (_, page) = http(
            &h,
            &format!(
                "/api/v1/usage?kind=d1_bytes&since=2026-12-01T00:00:00Z&project={}",
                first.expect("app").id
            ),
            Some(&token),
        )
        .await;
        assert!(!page.to_string().contains(SECRET));
        h.finish().await;
    }

    /// `d1_bytes` requires `instance:usage`: no bearer is 401 and a
    /// project-scoped grant is 403 (it learns nothing about any project).
    #[tokio::test]
    async fn d1_gauge_requires_instance_usage() {
        let h = Harness::new().await;
        let app = h.seed_app("d1-auth").await;
        let (status, _) = http(
            &h,
            &format!("/api/v1/usage?kind=d1_bytes&project={}", app.id),
            None,
        )
        .await;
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
        let (status, _) = http(
            &h,
            &format!("/api/v1/usage?kind=d1_bytes&project={}", app.id),
            Some(&bearer),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        h.finish().await;
    }

    /// Void CAS GC counters page exactly past many project-hours that share an
    /// hour and expand to two records each (the old floor-only cursor bound
    /// livelocked once `want` rows stayed before the cursor).
    #[tokio::test]
    async fn void_cas_gc_usage_pages_past_cursor_across_many_project_hours() {
        let h = Harness::new().await;
        let (_, service) = instance_grant(&h.state.pool, &[Scope::InstanceUsage]).await;
        let hour = current_hour();
        for i in 0..5 {
            sqlx::query(
                "INSERT INTO void_cas_gc_hour (project_id, bucket_hour, blobs, bytes) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(format!("project-{i}"))
            .bind(&hour)
            .bind(i + 1)
            .bind((i + 1) * 10)
            .execute(&h.state.pool)
            .await
            .expect("seed gc hour");
        }
        let mut cursor: Option<String> = None;
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..20 {
            let uri = match cursor.as_deref() {
                Some(cursor) => format!("/api/v1/usage?limit=1&cursor={cursor}"),
                None => "/api/v1/usage?limit=1".to_string(),
            };
            let (status, page) = http(&h, &uri, Some(&service)).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{page}");
            for record in page["records"].as_array().expect("records") {
                seen.push(record["recordId"].as_str().expect("recordId").to_string());
            }
            match page["nextCursor"].as_str() {
                Some(next) => cursor = Some(next.to_string()),
                None => break,
            }
        }
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 10, "five project-hours, two GC kinds each");
        h.finish().await;
    }
}
