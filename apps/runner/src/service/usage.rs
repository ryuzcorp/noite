//! Metering feed (stack spec §4.7): cursor-paged, at-least-once usage
//! records for per-project metering.
//!
//! One implementation behind `GET /api/v1/usage`: per-source fan-out over
//! the persisted counters, the durable D1 sampler rows, live storage
//! gauges, and the Void CAS inventory. Callers need `instance:usage`; the
//! read itself is audited (`usage.read`). Moved out of the REST layer so
//! the read path is a plain service call: decode (query) happens in the
//! handler, everything here takes plain values.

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
pub(crate) struct UsageCursor {
    pub(crate) window: String,
    pub(crate) project: String,
    pub(crate) kind: String,
    pub(crate) pos: String,
}

/// Split a page cursor back into its triple plus the optional `build_ms`
/// resume position. Ids, kinds and ISO timestamps never hold `|`, so the
/// segments split cleanly; anything else is a 400, never a silently
/// restarted page.
pub(crate) fn split_cursor(cursor: &str) -> Result<UsageCursor, ApiError> {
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

pub(crate) fn page_cursor(record: &UsageRecord) -> String {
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
pub(crate) fn cell_id(kind: &str, project: &str, window: &str) -> String {
    format!("{kind}:{project}:{window}")
}

/// Stable identity for one terminal build attempt: the persisted receipt's
/// table plus its row id, so several attempts in the same minute stay
/// distinct even though the wire `pos` is not serialized.
pub(crate) fn attempt_id(table: &str, id: &str) -> String {
    format!("build_ms:{table}:{id}")
}

/// Truncate an ISO timestamp to its UTC minute (`…T07:42:11.123Z` →
/// `…T07:42:00Z`). Falls back to the raw value when it is not that long —
/// the row still sorts, it just keeps its own shape.
pub(crate) fn minute_of(iso: &str) -> String {
    match iso.get(..16) {
        Some(prefix) => format!("{prefix}:00Z"),
        None => iso.to_string(),
    }
}

/// Current UTC hour (`…T07:00:00Z`), the window of every gauge record.
pub(crate) fn current_hour() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:00:00Z").to_string()
}

/// Default `since`: 24 h ago, minute-truncated.
pub(crate) fn default_since() -> String {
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
    let gauges = crate::telemetry::d1_usage::stored_gauges(&state.pool, project).await;
    if gauges.is_empty() {
        return Vec::new();
    }
    let serving: std::collections::HashMap<String, crate::telemetry::d1_usage::ServingId> =
        match project {
            Some(id) => match crate::telemetry::d1_usage::serving_id(&state.pool, id).await {
                Some(found) => {
                    let mut map = std::collections::HashMap::new();
                    map.insert(id.to_string(), found);
                    map
                }
                None => std::collections::HashMap::new(),
            },
            None => crate::telemetry::d1_usage::serving_ids(&state.pool).await,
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
        let current = crate::telemetry::d1_usage::current_revision(app);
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
pub(crate) fn split_bucket_uri(uri: &str) -> Option<(String, String)> {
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
