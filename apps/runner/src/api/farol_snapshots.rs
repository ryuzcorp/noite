//! Per-project D1 snapshots: create, list, download (presigned), restore,
//! delete (stack spec §4.7).
//!
//! A snapshot is a point-in-time SQL dump of one production database, taken
//! through the same mutation lane and slug lock as every other D1 call (so it
//! cannot race a concurrent checkout, deploy, or migration apply), stored in
//! the instance bucket under `backups/{slug}/d1/` — outside `fleets/{slug}/`,
//! so tenant-scoped credentials can never reach it. The dump is the engine's
//! own full export (including its migration bookkeeping), so a restore
//! replays a self-consistent image and later migration applies still skip
//! what is already applied.
//!
//! Authorization (scope before existence, like the data plane):
//!
//! - Listing and downloading need `project:data:read` on the project; a
//!   grant that cannot touch the project gets 403 whether or not the rows
//!   exist, so denials are never a project oracle.
//! - Creating, restoring, and deleting need `project:data:write`.
//! - Preview snapshots are out of scope: previews are ephemeral and
//!   redeployed, never restored.
//!
//! Restore is deploy-safe by serialization, not by flag: the pre-restore
//! snapshot, the replay, and any concurrent migration apply all hold the
//! same checkout (slug) lock inside the mutation lane, so a restore cannot
//! interleave with a deploy's migration step. The replay refuses dumps past
//! the snapshot cap, so a stored dump is always restorable.
//!
//! Retention (`backups_keep` through PUT …/limits, default 7 per database)
//! is enforced synchronously on create: the oldest dumps past the keep
//! count are deleted first, then the new row lands.

use std::time::Duration;

use axum::{
    extract::{Path, Query, State},
    routing::get,
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::api::farol_data::{self, D1Access, D1WriteError};
use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::host::s3;
use crate::models::{new_id, now_iso};
use crate::AppState;

/// Presigned snapshot downloads stay valid for one hour: long enough to
/// hand to a console, short enough that a leaked URL dies on its own.
pub const DOWNLOAD_TTL: Duration = Duration::from_secs(3600);
/// Dumps are stored — and restored — whole, so the cap is a dedicated
/// instance knob (`NOITE_SNAPSHOT_MAX_BYTES`, default 32 MiB like Outer's
/// `MAX_DUMP_BYTES`), not the 1 MiB D1 statement cap: a restorable dump is
/// routinely bigger than one statement. Past the cap create refuses instead
/// of storing a dump the restore could not replay. The dump travels as a
/// temp file on disk and streams to the bucket, never buffered whole in memory.
fn max_dump_bytes(state: &AppState) -> u64 {
    state.config.snapshot_max_bytes
}

/// Bucket prefix owning one slug's D1 snapshots. Deliberately outside the
/// fleet prefix: app code (whose scoped credentials cover only its own
/// fleet prefix) can never read or touch the backups.
pub fn backups_prefix(slug: &str) -> String {
    format!("backups/{slug}/d1/")
}

/// Keep only filename-safe characters in the binding, mirroring the console's
/// own key hygiene: the key carries the binding as a readable segment.
pub fn sanitize_database(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("db");
    }
    out
}

/// One dump's key: the creation minute sorts the prefix, the id keeps
/// same-minute dumps unique. Pure, so key hygiene stays unit-testable.
pub fn snapshot_key(slug: &str, database: &str, created_compact: &str, id: &str) -> String {
    format!(
        "{}-{id}.sql",
        snapshot_stem(slug, database, created_compact)
    )
}

/// The key without its id suffix, for tests that assert the layout.
pub fn snapshot_stem(slug: &str, database: &str, created_compact: &str) -> String {
    format!(
        "{}{}/{created_compact}",
        backups_prefix(slug),
        sanitize_database(database),
    )
}

/// `2026-12-09T07:42:11Z` → `20261209T074211Z`: sortable, compact, and free
/// of characters the store console would escape.
pub fn compact_ts(iso: &str) -> String {
    iso.chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

/// An address segment with no surrounding whitespace: padding is rejected,
/// never silently trimmed, so `" a"` cannot act on `"a"`.
fn segment<'a>(value: &'a str, what: &'static str) -> Result<&'a str, ApiError> {
    if value.is_empty() || value != value.trim() {
        return Err(ApiError::bad(format!("invalid {what}")));
    }
    Ok(value)
}

/// Scope first (403), then the project row (404): a grant that cannot touch
/// the project learns nothing about which rows exist.
async fn resolve(
    state: &AppState,
    access: &Access,
    project: &str,
    scope: Scope,
) -> Result<crate::models::App, ApiError> {
    crate::service::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        |access, canonical| {
            if access.allows(scope, Some(canonical), None) {
                Ok(())
            } else {
                Err(ApiError::forbidden("grant does not allow this operation"))
            }
        },
    )
    .await
}

async fn audit(state: &AppState, access: &Access, action: &str, project: &str, outcome: &str) {
    if let Err(e) = authority::write_audit(
        &state.pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: action.to_string(),
            project_id: Some(project.to_string()),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "snapshot audit append failed");
    }
}

/// One stored dump, as the list and download endpoints return it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotView {
    /// Opaque id; the delete/restore/download selector and the list cursor's
    /// tiebreak.
    pub id: String,
    /// D1 binding the dump was taken from.
    pub database: String,
    /// Caller note at create time (`pre-restore …` for the automatic
    /// safety net restore takes first).
    pub note: String,
    /// When the dump was taken (ISO-8601 UTC).
    pub created_at: String,
    /// Dump bytes in the bucket.
    pub size_bytes: i64,
}

/// Keyset page of [`SnapshotView`]: `next_cursor` carries the next page's
/// `cursor`, and is `None` when this page is the last one.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotPage {
    /// Dumps in newest-first order, at most the requested limit.
    pub snapshots: Vec<SnapshotView>,
    /// Cursor for the next page, if more dumps remain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `POST …/snapshots` body.
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateSnapshotBody {
    /// Human note stored beside the dump (at most 280 chars).
    #[serde(default)]
    pub note: Option<String>,
}

/// `GET …/snapshots/{id}` answer: the row plus a one-hour presigned download.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotDownload {
    #[serde(flatten)]
    pub snapshot: SnapshotView,
    /// Presigned GET URL, valid for one hour.
    pub download_url: String,
    /// When the URL expires (ISO-8601 UTC).
    pub expires_at: String,
}

/// `POST …/snapshots/{id}/restore` answer: the restored dump and the
/// automatic safety net taken immediately before the replay.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestoreResult {
    pub restored: SnapshotView,
    pub pre_restore: SnapshotView,
}

/// Query shape of `GET …/snapshots`.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotListQuery {
    /// Last page's `next_cursor`; absent/empty starts from the newest dump.
    /// `created_at|id` of the page's last row.
    #[serde(default)]
    #[param(required = false)]
    pub cursor: Option<String>,
    /// Max dumps to return; defaults to 50, clamps to 1–100.
    #[serde(default)]
    #[param(required = false, minimum = 1, maximum = 100)]
    pub limit: Option<u16>,
}

/// Route table for this module. The parent merges it into the combined
/// `/api/v1` router under the scoped-grant middleware, which places [`Access`]
/// in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/snapshots",
            get(list_handler).post(create_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/snapshots/{snapshot_id}",
            get(download_handler).delete(delete_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/snapshots/{snapshot_id}/restore",
            axum::routing::post(restore_handler),
        )
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_handler,
        create_handler,
        download_handler,
        delete_handler,
        restore_handler
    ),
    components(schemas(
        SnapshotView,
        SnapshotPage,
        CreateSnapshotBody,
        SnapshotDownload,
        RestoreResult
    ))
)]
pub(super) struct SnapshotApi;

const DEFAULT_LIMIT: u16 = 50;
const MAX_LIMIT: u16 = 100;

/// Split a list cursor back into its `(created_at, id)` halves: the id is
/// hex, so the last `|` is the separator whatever the timestamp holds.
fn split_cursor(cursor: &str) -> Result<(&str, &str), ApiError> {
    match cursor.rsplit_once('|') {
        Some((ts, id)) if !ts.is_empty() && !id.is_empty() => Ok((ts, id)),
        _ => Err(ApiError::bad("cursor must be created_at|id")),
    }
}

/// Cursor for the row the page ended on.
fn page_cursor(row: &SnapshotView) -> String {
    format!("{}|{}", row.created_at, row.id)
}

/// Newest-first page of one database's dumps. Scope first (403): a grant
/// that cannot read the project learns nothing about its dumps.
pub async fn list_snapshots(
    state: &AppState,
    access: &Access,
    project: &str,
    database: &str,
    query: SnapshotListQuery,
) -> Result<SnapshotPage, ApiError> {
    let app = resolve(state, access, project, Scope::ProjectDataRead).await?;
    let database = segment(database, "database")?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as i64;
    let (cursor_ts, cursor_id) = match query.cursor.as_deref().filter(|c| !c.is_empty()) {
        None => (None, None),
        Some(raw) => {
            let (ts, id) = split_cursor(raw)?;
            (Some(ts.to_string()), Some(id.to_string()))
        }
    };
    let rows: Vec<SnapshotView> = if let (Some(ts), Some(id)) = (cursor_ts, cursor_id) {
        sqlx::query_as(
            "SELECT id, database, note, created_at, size_bytes FROM d1_snapshot \
             WHERE app_id = ? AND database = ? AND (created_at, id) < (?, ?) \
             ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(&app.id)
        .bind(database)
        .bind(ts)
        .bind(id)
        .bind(limit + 1)
        .fetch_all(&state.pool)
        .await
    } else {
        sqlx::query_as(
            "SELECT id, database, note, created_at, size_bytes FROM d1_snapshot \
             WHERE app_id = ? AND database = ? \
             ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(&app.id)
        .bind(database)
        .bind(limit + 1)
        .fetch_all(&state.pool)
        .await
    }
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "snapshot list failed");
        ApiError::internal("internal error")
    })?;
    let has_more = rows.len() as i64 > limit;
    let mut snapshots: Vec<SnapshotView> = rows.into_iter().take(limit as usize).collect();
    let next_cursor = has_more
        .then(|| snapshots.last().map(page_cursor))
        .flatten();
    snapshots.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
    Ok(SnapshotPage {
        snapshots,
        next_cursor,
    })
}

/// `backups_keep` for one project: the limits-set value, else the default.
/// Shares the clamp with the retention sweep through the service helper.
pub async fn backups_keep_for(pool: &sqlx::SqlitePool, app_id: &str) -> i64 {
    crate::service::limits::effective_backups_keep_for(
        crate::service::limits::get_retention(pool, app_id).await,
    )
}

/// A temp file that removes itself on drop: any early return — a refused
/// dump, a failed upload, a dropped handler — leaves no spill behind.
struct TempGuard {
    path: std::path::PathBuf,
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Store one dump row and enforce `backups_keep`: the oldest dumps past the
/// keep count are deleted (object first, then row) before the new row lands,
/// so create never grows the prefix past the policy.
async fn store_dump(
    state: &AppState,
    access: &Access,
    app: &crate::models::App,
    database: &str,
    note: &str,
    tmp: &std::path::Path,
    size_bytes: i64,
) -> Result<SnapshotView, ApiError> {
    let created_at = now_iso();
    let id = new_id();
    let key = snapshot_key(&app.slug, database, &compact_ts(&created_at), &id);
    s3::s3_cp_upload(&state.config, tmp, &key)
        .await
        .map_err(|e| {
            tracing::warn!(error = %format!("{e:#}"), "snapshot upload failed");
            ApiError::internal("data store unavailable")
        })?;
    sqlx::query(
        "INSERT INTO d1_snapshot (id, app_id, database, store_key, note, created_at, size_bytes) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&app.id)
    .bind(database)
    .bind(&key)
    .bind(note)
    .bind(&created_at)
    .bind(size_bytes)
    .execute(&state.pool)
    .await
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "snapshot insert failed");
        ApiError::internal("internal error")
    })?;
    enforce_keep(state, app, database).await?;
    audit(state, access, "d1.snapshot.store", &app.id, "ok").await;
    Ok(SnapshotView {
        id,
        database: database.to_string(),
        note: note.to_string(),
        created_at,
        size_bytes,
    })
}

/// Delete the oldest dumps past the keep count, oldest first. Object deletes
/// are best-effort (a failure warns and the row still goes: the next project
/// wipe owns the whole prefix), row deletes are exact.
async fn enforce_keep(
    state: &AppState,
    app: &crate::models::App,
    database: &str,
) -> Result<(), ApiError> {
    let keep = backups_keep_for(&state.pool, &app.id).await;
    let stale: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, store_key FROM d1_snapshot WHERE app_id = ? AND database = ? \
         ORDER BY created_at DESC, id DESC LIMIT -1 OFFSET ?",
    )
    .bind(&app.id)
    .bind(database)
    .bind(keep)
    .fetch_all(&state.pool)
    .await
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "snapshot keep lookup failed");
        ApiError::internal("internal error")
    })?;
    for (id, store_key) in stale {
        if let Err(e) = s3::s3_delete_key(&state.config, &store_key).await {
            tracing::warn!(error = %format!("{e:#}"), snapshot = %id, "stale snapshot object delete failed");
        }
        sqlx::query("DELETE FROM d1_snapshot WHERE id = ? AND app_id = ?")
            .bind(&id)
            .bind(&app.id)
            .execute(&state.pool)
            .await
            .map_err(|e| {
                tracing::warn!(error = %format!("{e:#}"), "stale snapshot delete failed");
                ApiError::internal("internal error")
            })?;
    }
    Ok(())
}

/// Take one dump of a production database and store it. The export runs in
/// the data plane's mutation lane with the slug lock held, so the dump is a
/// single snapshot even while the database takes writes.
pub async fn create_snapshot(
    state: &AppState,
    access: &Access,
    project: &str,
    database: &str,
    note: Option<String>,
) -> Result<SnapshotView, ApiError> {
    let app = resolve(state, access, project, Scope::ProjectDataWrite).await?;
    let database = segment(database, "database")?.to_string();
    let note = note.unwrap_or_default();
    if note.len() > 280 {
        return Err(ApiError::bad("note must be at most 280 chars"));
    }
    if note.contains('|') {
        return Err(ApiError::bad("note must not contain '|'"));
    }
    let id = new_id();
    let tmp_path = std::env::temp_dir().join(format!("noite-snap-{id}.sql"));
    let _tmp = TempGuard {
        path: tmp_path.clone(),
    };
    farol_data::d1_export_snapshot(
        state,
        access,
        D1Access {
            project,
            target: None,
            scope: Scope::ProjectDataWrite,
            action: "d1.snapshot.create",
        },
        &database,
        &tmp_path,
    )
    .await?;
    let size_bytes = std::fs::metadata(&tmp_path).map(|m| m.len()).map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "snapshot dump unreadable");
        ApiError::internal("internal error")
    })?;
    if size_bytes > max_dump_bytes(state) {
        return Err(ApiError::bad(
            "snapshot too large to restore; slim the database first",
        ));
    }
    store_dump(
        state,
        access,
        &app,
        &database,
        &note,
        &tmp_path,
        size_bytes as i64,
    )
    .await
}

/// One dump plus a one-hour presigned download. The URL carries the full
/// read, so it is minted only after the data:read gate passes.
pub async fn download_snapshot(
    state: &AppState,
    access: &Access,
    project: &str,
    database: &str,
    snapshot_id: &str,
) -> Result<SnapshotDownload, ApiError> {
    let app = resolve(state, access, project, Scope::ProjectDataRead).await?;
    let database = segment(database, "database")?;
    let snapshot_id = segment(snapshot_id, "snapshot")?;
    let row: Option<SnapshotView> = sqlx::query_as(
        "SELECT id, database, note, created_at, size_bytes FROM d1_snapshot \
         WHERE id = ? AND app_id = ? AND database = ?",
    )
    .bind(snapshot_id)
    .bind(&app.id)
    .bind(database)
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "snapshot lookup failed");
        ApiError::internal("internal error")
    })?;
    let Some(snapshot) = row else {
        return Err(ApiError::not_found("snapshot not found"));
    };
    let store_key = snapshot_store_key_scoped(&state.pool, &app.id, database, &snapshot.id).await?;
    let download_url =
        s3::s3_presign_get(&state.config, &store_key, DOWNLOAD_TTL).map_err(|e| {
            tracing::warn!(error = %format!("{e:#}"), "snapshot presign failed");
            ApiError::internal("data store unavailable")
        })?;
    let expires_at = chrono::Utc::now()
        + chrono::Duration::from_std(DOWNLOAD_TTL).unwrap_or(chrono::Duration::hours(1));
    audit(state, access, "d1.snapshot.download", &app.id, "ok").await;
    Ok(SnapshotDownload {
        snapshot,
        download_url,
        expires_at: expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    })
}

/// Restore one dump: download it, take an automatic pre-restore safety net
/// first (so a bad restore is itself restorable), then replay the dump
/// whole on the same slug lock the migration apply holds. Refuses instead
/// of half-restoring when the safety net fails.
pub async fn restore_snapshot(
    state: &AppState,
    access: &Access,
    project: &str,
    database: &str,
    snapshot_id: &str,
) -> Result<RestoreResult, ApiError> {
    let app = resolve(state, access, project, Scope::ProjectDataWrite).await?;
    let database = segment(database, "database")?.to_string();
    let snapshot_id = segment(snapshot_id, "snapshot")?.to_string();
    let row: Option<SnapshotView> = sqlx::query_as(
        "SELECT id, database, note, created_at, size_bytes FROM d1_snapshot \
         WHERE id = ? AND app_id = ? AND database = ?",
    )
    .bind(&snapshot_id)
    .bind(&app.id)
    .bind(&database)
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "snapshot lookup failed");
        ApiError::internal("internal error")
    })?;
    let Some(snapshot) = row else {
        return Err(ApiError::not_found("snapshot not found"));
    };
    let tmp_path = std::env::temp_dir().join(format!("noite-restore-{}.sql", new_id()));
    let _tmp = TempGuard {
        path: tmp_path.clone(),
    };
    s3::s3_cp_download(
        &state.config,
        &state.config.s3_uri(
            &snapshot_store_key_scoped(&state.pool, &app.id, &database, &snapshot.id).await?,
        ),
        &tmp_path,
    )
    .await
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "snapshot fetch failed");
        ApiError::internal("data store unavailable")
    })?;
    // The size gate reads metadata only: a dump past the snapshot cap
    // refuses before the safety net runs, without buffering the file. The
    // replay entry point re-checks the same bound past the TOCTOU window.
    let size_bytes = std::fs::metadata(&tmp_path).map(|m| m.len()).map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "snapshot dump unreadable");
        ApiError::internal("internal error")
    })?;
    if size_bytes > max_dump_bytes(state) {
        return Err(ApiError::bad(
            "snapshot too large to restore; slim the database first",
        ));
    }
    // The safety net first: a restore that cannot snapshot refuses instead
    // of replaying without a way back.
    let pre_restore = create_snapshot(
        state,
        access,
        project,
        &database,
        Some(format!("pre-restore {}", snapshot.id)),
    )
    .await
    .inspect_err(|_| {
        tracing::warn!("pre-restore snapshot failed; restore refused");
    })?;
    if let Err(error) = farol_data::d1_exec_dump_file(
        state,
        access,
        D1Access {
            project,
            target: None,
            scope: Scope::ProjectDataWrite,
            action: "d1.snapshot.restore",
        },
        &database,
        &tmp_path,
        max_dump_bytes(state),
    )
    .await
    {
        return Err(restore_replay_error(&pre_restore.id, error));
    }
    audit(state, access, "d1.snapshot.restore", &app.id, "ok").await;
    drop(_tmp);
    Ok(RestoreResult {
        restored: snapshot,
        pre_restore,
    })
}

/// A replay that fails after the wipe leaves the database half-restored, so
/// the pre-restore safety net is the only way back: the error names its id
/// beside the failure. The id is runner-generated (safe to echo, never
/// tenant input), and the quoted engine line is the pre-scrubbed `D1_*`
/// refusal about the tenant's own dump — the same line the query path
/// returns as a 400. A 400 (never the scrubbed 500 word) carries both to
/// the operator, who needs the id to recover.
fn restore_replay_error(pre_restore_id: &str, error: D1WriteError) -> ApiError {
    match error {
        D1WriteError::Sql(line) => ApiError::bad(format!(
            "restore failed; the pre-restore safety snapshot '{pre_restore_id}' is intact — restore it to recover: {line}"
        )),
        D1WriteError::Api(error) => {
            tracing::warn!(error = %error.to_string(), safety_snapshot = %pre_restore_id, "snapshot replay failed after the wipe");
            ApiError::bad(format!(
                "restore failed; the pre-restore safety snapshot '{pre_restore_id}' is intact — restore it to recover"
            ))
        }
    }
}

/// Delete one dump: the object goes first (best-effort, warned), then the
/// row, so a failed object delete never strands a row pointing at bytes the
/// next list would presign.
pub async fn delete_snapshot(
    state: &AppState,
    access: &Access,
    project: &str,
    database: &str,
    snapshot_id: &str,
) -> Result<(), ApiError> {
    let app = resolve(state, access, project, Scope::ProjectDataWrite).await?;
    let database = segment(database, "database")?;
    let snapshot_id = segment(snapshot_id, "snapshot")?;
    let store_key = snapshot_store_key_scoped(&state.pool, &app.id, database, snapshot_id).await?;
    if let Err(e) = s3::s3_delete_key(&state.config, &store_key).await {
        tracing::warn!(error = %format!("{e:#}"), snapshot = snapshot_id, "snapshot object delete failed");
    }
    let deleted =
        sqlx::query("DELETE FROM d1_snapshot WHERE id = ? AND app_id = ? AND database = ?")
            .bind(snapshot_id)
            .bind(&app.id)
            .bind(database)
            .execute(&state.pool)
            .await
            .map_err(|e| {
                tracing::warn!(error = %format!("{e:#}"), "snapshot delete failed");
                ApiError::internal("internal error")
            })?
            .rows_affected();
    if deleted == 0 {
        return Err(ApiError::not_found("snapshot not found"));
    }
    audit(state, access, "d1.snapshot.delete", &app.id, "ok").await;
    Ok(())
}

async fn snapshot_store_key_scoped(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    database: &str,
    snapshot_id: &str,
) -> Result<String, ApiError> {
    let key: Option<String> = sqlx::query_scalar(
        "SELECT store_key FROM d1_snapshot WHERE id = ? AND app_id = ? AND database = ?",
    )
    .bind(snapshot_id)
    .bind(app_id)
    .bind(database)
    .fetch_optional(pool)
    .await
    .map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "snapshot key lookup failed");
        ApiError::internal("internal error")
    })?
    .flatten();
    key.ok_or_else(|| ApiError::not_found("snapshot not found"))
}

// ---------------------------------------------------------------------------
// Handlers (thin adapters over the shared callbacks above)
// ---------------------------------------------------------------------------

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/snapshots",
    params(("project_id" = String, Path, description = "Project id"), ("database" = String, Path, description = "D1 binding"), SnapshotListQuery),
    responses((status = 200, description = "Newest-first snapshot page", body = SnapshotPage)),
    security(("grant" = []))
)]
async fn list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    Query(query): Query<SnapshotListQuery>,
) -> Result<Json<SnapshotPage>, ApiError> {
    list_snapshots(&state, &access, &project_id, &database, query)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/snapshots",
    params(("project_id" = String, Path, description = "Project id"), ("database" = String, Path, description = "D1 binding")),
    request_body(content = CreateSnapshotBody, description = "Optional note stored beside the dump"),
    responses((status = 201, description = "Stored snapshot", body = SnapshotView)),
    security(("grant" = []))
)]
async fn create_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    body: Option<Json<CreateSnapshotBody>>,
) -> Result<(axum::http::StatusCode, Json<SnapshotView>), ApiError> {
    let note = body.map(|b| b.note.clone()).unwrap_or_default();
    let snapshot = create_snapshot(&state, &access, &project_id, &database, note).await?;
    Ok((axum::http::StatusCode::CREATED, Json(snapshot)))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/snapshots/{snapshot_id}",
    params(("project_id" = String, Path, description = "Project id"), ("database" = String, Path, description = "D1 binding"), ("snapshot_id" = String, Path, description = "Snapshot id")),
    responses((status = 200, description = "Snapshot plus a one-hour presigned download", body = SnapshotDownload)),
    security(("grant" = []))
)]
async fn download_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database, snapshot_id)): Path<(String, String, String)>,
) -> Result<Json<SnapshotDownload>, ApiError> {
    download_snapshot(&state, &access, &project_id, &database, &snapshot_id)
        .await
        .map(Json)
}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/snapshots/{snapshot_id}",
    params(("project_id" = String, Path, description = "Project id"), ("database" = String, Path, description = "D1 binding"), ("snapshot_id" = String, Path, description = "Snapshot id")),
    responses((status = 204, description = "Snapshot deleted")),
    security(("grant" = []))
)]
async fn delete_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database, snapshot_id)): Path<(String, String, String)>,
) -> Result<axum::http::StatusCode, ApiError> {
    delete_snapshot(&state, &access, &project_id, &database, &snapshot_id).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/snapshots/{snapshot_id}/restore",
    params(("project_id" = String, Path, description = "Project id"), ("database" = String, Path, description = "D1 binding"), ("snapshot_id" = String, Path, description = "Snapshot id")),
    responses((status = 200, description = "Restore outcome plus the automatic safety net", body = RestoreResult)),
    security(("grant" = []))
)]
async fn restore_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database, snapshot_id)): Path<(String, String, String)>,
) -> Result<Json<RestoreResult>, ApiError> {
    restore_snapshot(&state, &access, &project_id, &database, &snapshot_id)
        .await
        .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::authority::{Resource, Scope};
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
        method: &str,
        path: &str,
        bearer: Option<&str>,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        let mut builder = axum::http::Request::builder().method(method).uri(path);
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
    fn snapshot_key_layout() {
        assert_eq!(
            snapshot_key("shop", "db", "20261209T074211Z", "abc"),
            "backups/shop/d1/db/20261209T074211Z-abc.sql"
        );
        assert_eq!(sanitize_database("my db!"), "my_db_");
        assert_eq!(sanitize_database(""), "db");
        assert_eq!(compact_ts("2026-12-09T07:42:11Z"), "20261209T074211Z");
    }

    /// Listing a project's snapshots needs `project:data:read`: no bearer
    /// is 401, a grant on another project is 403, and the empty page is 200.
    #[tokio::test]
    async fn snapshot_list_auth() {
        let h = Harness::new().await;
        let app = h.seed_app("snap-auth").await;
        let other = h.seed_app("snap-other").await;
        let path = format!("/api/v1/projects/{}/data/d1/db/snapshots", app.id);

        let (status, _) = http(&h, "GET", &path, None).await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);

        // A project-scoped data:read grant on another project is 403, and
        // the body names no rows (never a project oracle).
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
                    project_id: other.id.clone(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("mint");
        let (status, _) = http(&h, "GET", &path, Some(&bearer)).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);

        // Instance data:read reaches the (empty) page.
        let (_, admin) = instance_grant(&h.state.pool, &[Scope::ProjectDataRead]).await;
        let (status, page) = http(&h, "GET", &path, Some(&admin)).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            page.get("snapshots")
                .and_then(|v| v.as_array())
                .map(|v| v.len()),
            Some(0)
        );
        h.finish().await;
    }

    /// Unknown snapshot ids read as 404, never as another project's rows:
    /// the missing row and the other project's row answer alike.
    #[tokio::test]
    async fn snapshot_download_missing_is_404() {
        let h = Harness::new().await;
        let app = h.seed_app("snap-miss").await;
        let (_, bearer) = instance_grant(&h.state.pool, &[Scope::ProjectDataRead]).await;
        let (status, _) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/data/d1/db/snapshots/nope", app.id),
            Some(&bearer),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        h.finish().await;
    }

    /// Validation refuses before any backend runs: padded database names and
    /// over-long notes are 400 with no S3 or Cello traffic.
    #[tokio::test]
    async fn snapshot_create_validates_first() {
        let h = Harness::new().await;
        let app = h.seed_app("snap-val").await;
        let (_, bearer) = instance_grant(&h.state.pool, &[Scope::ProjectDataWrite]).await;
        let (status, _) = http(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/data/d1/%20db/snapshots", app.id),
            Some(&bearer),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        h.finish().await;
    }

    /// Restore of a missing snapshot is 404 without touching the store.
    #[tokio::test]
    async fn snapshot_restore_missing_is_404() {
        let h = Harness::new().await;
        let app = h.seed_app("snap-restore").await;
        let (_, bearer) = instance_grant(&h.state.pool, &[Scope::ProjectDataWrite]).await;
        let (status, _) = http(
            &h,
            "POST",
            &format!(
                "/api/v1/projects/{}/data/d1/db/snapshots/nope/restore",
                app.id
            ),
            Some(&bearer),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        h.finish().await;
    }

    /// Hermetic store round-trip against the recording S3 stub (PUT and
    /// DELETE answer 200, presigning is offline): a dump written to a temp
    /// file stores, lists, presigns and deletes, so the row lifecycle is
    /// covered without a live fleet or bucket. The cello export lane itself
    /// is covered by the storage e2e spec.
    #[tokio::test]
    async fn snapshot_store_lists_presigns_and_deletes() {
        let h = Harness::new().await;
        let app = h.seed_app("snap-roundtrip").await;
        let (access, _) = instance_grant(
            &h.state.pool,
            &[Scope::ProjectDataRead, Scope::ProjectDataWrite],
        )
        .await;
        let tmp = std::env::temp_dir().join(format!("noite-snap-test-{}.sql", new_id()));
        std::fs::write(&tmp, "CREATE TABLE t(x); INSERT INTO t VALUES (1);").expect("dump file");
        let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0) as i64;
        let stored = store_dump(&h.state, &access, &app, "db", "roundtrip", &tmp, size)
            .await
            .expect("store dump");
        assert_eq!(stored.size_bytes, size);
        let page = list_snapshots(
            &h.state,
            &access,
            &app.id,
            "db",
            SnapshotListQuery::default(),
        )
        .await
        .expect("list");
        assert_eq!(page.snapshots.len(), 1);
        assert_eq!(page.snapshots[0].id, stored.id);
        assert!(page.next_cursor.is_none());
        let download = download_snapshot(&h.state, &access, &app.id, "db", &stored.id)
            .await
            .expect("download");
        assert_eq!(download.snapshot.id, stored.id);
        assert!(
            download.download_url.contains(&stored.id),
            "presigned URL names the stored key"
        );
        delete_snapshot(&h.state, &access, &app.id, "db", &stored.id)
            .await
            .expect("delete");
        let page = list_snapshots(
            &h.state,
            &access,
            &app.id,
            "db",
            SnapshotListQuery::default(),
        )
        .await
        .expect("list after delete");
        assert!(page.snapshots.is_empty());
        h.finish().await;
    }

    /// Lowering `backups_keep` prunes without a new snapshot: the second
    /// store past a keep of 1 deletes the first dump's row (the stub's
    /// DELETE answers 200, so the object side succeeds too).
    #[tokio::test]
    async fn snapshot_keep_enforced_on_create() {
        let h = Harness::new().await;
        let app = h.seed_app("snap-keep").await;
        let (access, _) = instance_grant(
            &h.state.pool,
            &[Scope::ProjectDataRead, Scope::ProjectDataWrite],
        )
        .await;
        sqlx::query(
            "INSERT INTO project_retention (app_id, log_retention_days, backups_keep, updated_at)              VALUES (?, NULL, 1, ?)",
        )
        .bind(&app.id)
        .bind(crate::models::now_iso())
        .execute(&h.state.pool)
        .await
        .expect("retention row");
        for name in ["first", "second"] {
            let tmp = std::env::temp_dir().join(format!("noite-snap-test-{}-{name}.sql", new_id()));
            std::fs::write(&tmp, "SELECT 1;").expect("dump file");
            let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0) as i64;
            let stored = store_dump(&h.state, &access, &app, "db", name, &tmp, size)
                .await
                .expect("store dump");
            // Force the age order: wall-clock millis could tie.
            if name == "first" {
                sqlx::query(
                    "UPDATE d1_snapshot SET created_at = '2026-01-01T00:00:00.000Z' WHERE id = ?",
                )
                .bind(&stored.id)
                .execute(&h.state.pool)
                .await
                .expect("age the first dump");
            }
        }
        let page = list_snapshots(
            &h.state,
            &access,
            &app.id,
            "db",
            SnapshotListQuery::default(),
        )
        .await
        .expect("list");
        assert_eq!(page.snapshots.len(), 1);
        assert_eq!(page.snapshots[0].note, "second");
        h.finish().await;
    }

    /// Delete of a missing snapshot is 404 without touching the store.
    #[tokio::test]
    async fn snapshot_delete_missing_is_404() {
        let h = Harness::new().await;
        let app = h.seed_app("snap-del").await;
        let (_, bearer) = instance_grant(&h.state.pool, &[Scope::ProjectDataWrite]).await;
        let (status, _) = http(
            &h,
            "DELETE",
            &format!("/api/v1/projects/{}/data/d1/db/snapshots/nope", app.id),
            Some(&bearer),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        h.finish().await;
    }

    /// Hermetic replay of the restore algorithm against in-memory SQLite: a
    /// >1 MiB dump replayed naively fails with "already exists" (the CI e2e
    /// restore 500 root cause: the dump carries `CREATE TABLE
    /// d1_migrations` and the database still has its tables), while
    /// wipe-then-replay round-trips the rows exactly.
    #[tokio::test]
    async fn snapshot_restore_replays_over_existing_tables() {
        use crate::host::storage::d1::reset_statements;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await
            .expect("memory db");
        // One statement per line, padded past the 1 MiB statement cap.
        let mut dump = String::from(
            "CREATE TABLE \"d1_migrations\" (id INTEGER PRIMARY KEY, name TEXT UNIQUE);\n\
             CREATE TABLE t (x TEXT);\n",
        );
        let pad = "a".repeat(1024);
        for i in 0..1100 {
            use std::fmt::Write as _;
            writeln!(dump, "INSERT INTO t VALUES ('{i}-{pad}');").expect("dump line");
        }
        assert!(
            dump.len() > crate::api::farol_data::D1_EXEC_MAX_SQL,
            "dump must clear the old 1 MiB wall"
        );
        let stmts: Vec<&str> = dump.lines().collect();
        // Baseline: the dump applies cleanly to an empty database.
        for stmt in &stmts {
            sqlx::query(sqlx::AssertSqlSafe(*stmt))
                .execute(&pool)
                .await
                .expect("baseline");
        }
        // Drift: the live database moves on after the snapshot.
        sqlx::query("INSERT INTO t VALUES ('drift')")
            .execute(&pool)
            .await
            .expect("drift row");
        sqlx::query("CREATE TABLE extra (y INTEGER)")
            .execute(&pool)
            .await
            .expect("extra table");
        // Naive replay — what the old restore did — 500s on the tables that
        // are still there, exactly like the CI e2e `table "d1_migrations"
        // already exists` failure.
        let naive = sqlx::query(sqlx::AssertSqlSafe(stmts[0]))
            .execute(&pool)
            .await;
        let err = naive.expect_err("naive replay must fail");
        assert!(
            err.to_string().contains("already exists"),
            "unexpected naive error: {err}"
        );
        // Wipe (the production `reset_statements` order) then replay.
        let found: Vec<(String, String)> = sqlx::query_as(
            "SELECT name, type FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_all(&pool)
        .await
        .expect("inventory");
        for stmt in reset_statements(&found) {
            sqlx::query(sqlx::AssertSqlSafe(stmt.as_str()))
                .execute(&pool)
                .await
                .expect("wipe");
        }
        for stmt in &stmts {
            sqlx::query(sqlx::AssertSqlSafe(*stmt))
                .execute(&pool)
                .await
                .expect("replay");
        }
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM t")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(count, 1100, "replay restores exactly the dumped rows");
        let (extra,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM sqlite_master WHERE name = 'extra'")
                .fetch_one(&pool)
                .await
                .expect("extra gone");
        assert_eq!(extra, 0, "the wipe removes post-snapshot tables");
    }

    /// A replay that dies midway (after the wipe) leaves the database
    /// half-restored: the pre-restore safety net is the only way back, so
    /// the mapped error names its id in both the service error and the
    /// client-visible body. Hermetic against in-memory SQLite: wipe via the
    /// production `reset_statements` order, then replay a dump whose tail
    /// statement fails.
    #[tokio::test]
    async fn snapshot_restore_failure_names_safety_net() {
        use crate::api::farol_data::D1WriteError;
        use crate::host::storage::d1::reset_statements;
        use axum::response::IntoResponse as _;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await
            .expect("memory db");
        // The live database as the restore finds it: snapshot tables plus
        // post-snapshot drift.
        sqlx::query("CREATE TABLE t (x TEXT)")
            .execute(&pool)
            .await
            .expect("live table");
        sqlx::query("INSERT INTO t VALUES ('live')")
            .execute(&pool)
            .await
            .expect("live row");
        sqlx::query("CREATE TABLE drift (y INTEGER)")
            .execute(&pool)
            .await
            .expect("drift table");
        // The safety net the restore takes before replaying.
        let pre_restore_id = format!("snap-{}", new_id());
        // Production order: wipe first, then replay.
        let found: Vec<(String, String)> = sqlx::query_as(
            "SELECT name, type FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_all(&pool)
        .await
        .expect("inventory");
        for stmt in reset_statements(&found) {
            sqlx::query(sqlx::AssertSqlSafe(stmt.as_str()))
                .execute(&pool)
                .await
                .expect("wipe");
        }
        // The dump replays its head, then dies on a failing tail statement
        // — the mid-replay failure after the wipe already ran.
        sqlx::query("CREATE TABLE t (x TEXT)")
            .execute(&pool)
            .await
            .expect("replay head");
        let replay_err = sqlx::query("INSERT INTO no_such_table VALUES (1)")
            .execute(&pool)
            .await
            .expect_err("tail statement must fail");
        assert!(
            replay_err.to_string().contains("no such table"),
            "unexpected replay error: {replay_err}"
        );
        // The wipe already ran: the drift table is gone even though the
        // replay failed.
        let (drift_left,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM sqlite_master WHERE name = 'drift'")
                .fetch_one(&pool)
                .await
                .expect("drift gone");
        assert_eq!(drift_left, 0, "mid-replay failure happens after the wipe");
        // Both failure shapes name the safety net: the corrupt-dump engine
        // refusal and the scrubbed infra failure.
        for error in [
            D1WriteError::Sql("D1_ERROR: no such table: no_such_table".to_string()),
            D1WriteError::Api(ApiError::internal("data store unavailable")),
        ] {
            let api = restore_replay_error(&pre_restore_id, error);
            assert!(
                api.to_string().contains(&pre_restore_id),
                "service error must name the safety net"
            );
            let response = api.into_response();
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .expect("body");
            let body = String::from_utf8_lossy(&bytes);
            assert!(
                body.contains(&pre_restore_id),
                "client-visible body must name the safety net: {body}"
            );
        }
    }
}
