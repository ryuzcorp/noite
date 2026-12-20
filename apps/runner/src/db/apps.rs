//! App rows, custom domains, edge limits, and app lifecycle state.

use sqlx::SqlitePool;

use crate::config::is_local_domain;
use crate::models::{
    new_id, now_iso, App, AppDomain, AppLimit, AppStatus, DesiredState, DomainStatus, LookTokenRow,
    ProjectEdge, ProjectStateRow, StatusWrite, WriteGuard,
};

use super::APP_COLS;

/// Record the Wrangler config (JSON) the last successful deploy uploaded.
pub async fn set_deployed_config(
    pool: &SqlitePool,
    app_id: &str,
    config: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
        .bind(config)
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Terminal state of a background import (A2): `provisioned` on success — the
/// deploy pipeline takes over from there — or `error` with the message. Guarded
/// on `status = 'importing'`, so a push that raced the import and already
/// started a deploy is never clobbered. Returns whether the outcome landed
/// (a refusal means the import lost the race and its outcome is advisory
/// only).
pub async fn finish_app_import(
    pool: &SqlitePool,
    id: &str,
    next: AppStatus,
    last_error: Option<&str>,
) -> sqlx::Result<StatusWrite> {
    const IMPORTING: &[AppStatus] = &[AppStatus::Importing];
    write_app_status(
        pool,
        id,
        next,
        last_error,
        None,
        WriteGuard::From(IMPORTING),
    )
    .await
}

/// Record the `source` (JSON) an app was created from, so a failed import can
/// be retried (A2). `None` clears it.
pub async fn set_app_import_source(
    pool: &SqlitePool,
    id: &str,
    source: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE app SET import_source = ?, updated_at = ? WHERE id = ?")
        .bind(source)
        .bind(now_iso())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Record the origin sha an import or GitHub sync last synced to. Best
/// effort: a lost write only makes the next sync status count more local
/// history, never a wrong tree.
pub async fn set_last_sync_sha(pool: &SqlitePool, id: &str, sha: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE app SET last_sync_sha = ?, updated_at = ? WHERE id = ?")
        .bind(sha)
        .bind(now_iso())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn list_apps(pool: &SqlitePool) -> sqlx::Result<Vec<App>> {
    let sql = format!("SELECT {APP_COLS} FROM app ORDER BY created_at DESC");
    sqlx::query_as::<_, App>(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
}

pub async fn list_all_apps(pool: &SqlitePool) -> sqlx::Result<Vec<App>> {
    let sql = format!("SELECT {APP_COLS} FROM app ORDER BY created_at ASC");
    sqlx::query_as::<_, App>(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
}

pub async fn get_app(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<App>> {
    let sql = format!("SELECT {APP_COLS} FROM app WHERE id = ?");
    sqlx::query_as::<_, App>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn get_app_by_slug(pool: &SqlitePool, slug: &str) -> sqlx::Result<Option<App>> {
    let sql = format!("SELECT {APP_COLS} FROM app WHERE slug = ?");
    sqlx::query_as::<_, App>(sqlx::AssertSqlSafe(sql))
        .bind(slug)
        .fetch_optional(pool)
        .await
}

/// Every custom-domain claim (the Caddyfile writer reads this once per
/// reconcile and keeps only verified rows; the UI lists an app's own rows
/// through `list_domains_for`).
pub async fn list_app_domains(pool: &SqlitePool) -> sqlx::Result<Vec<AppDomain>> {
    sqlx::query_as::<_, AppDomain>(
        "SELECT app_id, hostname, status, token, verified_at, created_at FROM app_domain ORDER BY hostname",
    )
    .fetch_all(pool)
    .await
}

pub async fn list_domains_for(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Vec<AppDomain>> {
    sqlx::query_as::<_, AppDomain>(
        "SELECT app_id, hostname, status, token, verified_at, created_at FROM app_domain WHERE app_id = ? ORDER BY hostname",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await
}

/// One app's claim for a hostname, if any (pending or verified).
pub async fn domain_claim(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
) -> sqlx::Result<Option<AppDomain>> {
    sqlx::query_as::<_, AppDomain>(
        "SELECT app_id, hostname, status, token, verified_at, created_at FROM app_domain WHERE app_id = ? AND hostname = ?",
    )
    .bind(app_id)
    .bind(hostname)
    .fetch_optional(pool)
    .await
}

/// Resolve a request by custom hostname. Only a *verified* claim resolves:
/// a pending hostname answers the fallback page's "nothing here" instead of
/// the app, gets no route and mints no certificate (SPEC, Custom domains).
pub async fn get_app_by_domain(pool: &SqlitePool, hostname: &str) -> sqlx::Result<Option<App>> {
    let sql = format!(
        "SELECT {APP_COLS} FROM app WHERE id = (SELECT app_id FROM app_domain WHERE hostname = ? AND status = ?)"
    );
    sqlx::query_as::<_, App>(sqlx::AssertSqlSafe(sql))
        .bind(hostname)
        .bind(DomainStatus::Verified)
        .fetch_optional(pool)
        .await
}

/// The app whose claim for a hostname is verified, if any. Pending claims
/// never block each other — the first to verify wins — so this is the only
/// collision check `domains.add` runs before inserting.
pub async fn verified_domain_owner(
    pool: &SqlitePool,
    hostname: &str,
) -> sqlx::Result<Option<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT app_id FROM app_domain WHERE hostname = ? AND status = ?")
            .bind(hostname)
            .bind(DomainStatus::Verified)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(|(id,)| id).next())
}

/// Every app's own edge limits (the Caddyfile writer reads these once per
/// reconcile, next to the custom domains) and fleet memory overrides (the
/// fleet supervisor reads these on spawn).
pub async fn list_app_limits(pool: &SqlitePool) -> sqlx::Result<Vec<AppLimit>> {
    sqlx::query_as::<_, AppLimit>(
        "SELECT app_id, client_rpm, app_rpm, memory_mb, cpu_max_percent, pids_max, sleep_after_s FROM app_limit",
    )
    .fetch_all(pool)
    .await
}

/// One app's limits; `None` fields when it has never set any.
pub async fn get_app_limit(pool: &SqlitePool, app_id: &str) -> sqlx::Result<AppLimit> {
    let row = sqlx::query_as::<_, AppLimit>(
        "SELECT app_id, client_rpm, app_rpm, memory_mb, cpu_max_percent, pids_max, sleep_after_s FROM app_limit WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or_else(|| AppLimit {
        app_id: app_id.to_string(),
        ..AppLimit::default()
    }))
}

/// Replace an app's limits. All `None` drops the row: back to the platform
/// defaults. Generic over the executor so a limits write can join the edge
/// policy and retention rows in one transaction.
pub async fn set_app_limit<'e, E>(db: E, limit: &AppLimit) -> sqlx::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    if limit.client_rpm.is_none()
        && limit.app_rpm.is_none()
        && limit.memory_mb.is_none()
        && limit.cpu_max_percent.is_none()
        && limit.pids_max.is_none()
        && limit.sleep_after_s.is_none()
    {
        sqlx::query("DELETE FROM app_limit WHERE app_id = ?")
            .bind(&limit.app_id)
            .execute(db)
            .await?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO app_limit (app_id, client_rpm, app_rpm, memory_mb, cpu_max_percent, pids_max, sleep_after_s, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET client_rpm = excluded.client_rpm, \
         app_rpm = excluded.app_rpm, memory_mb = excluded.memory_mb, cpu_max_percent = excluded.cpu_max_percent, \
         pids_max = excluded.pids_max, sleep_after_s = excluded.sleep_after_s, updated_at = excluded.updated_at",
    )
    .bind(&limit.app_id)
    .bind(limit.client_rpm)
    .bind(limit.app_rpm)
    .bind(limit.memory_mb)
    .bind(limit.cpu_max_percent)
    .bind(limit.pids_max)
    .bind(limit.sleep_after_s)
    .bind(now_iso())
    .execute(db)
    .await?;
    Ok(())
}

/// Every project's edge state (stack spec §4.5): only rows that differ
/// from `active` are stored.
pub async fn list_project_states(pool: &SqlitePool) -> sqlx::Result<Vec<ProjectStateRow>> {
    sqlx::query_as::<_, ProjectStateRow>(
        "SELECT app_id, state, updated_at, updated_by FROM project_state",
    )
    .fetch_all(pool)
    .await
}

/// One project's edge state; `active` when it never set one.
pub async fn get_project_state(pool: &SqlitePool, app_id: &str) -> sqlx::Result<String> {
    let row: Option<(String,)> = sqlx::query_as("SELECT state FROM project_state WHERE app_id = ?")
        .bind(app_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(s,)| s).unwrap_or_else(|| "active".to_string()))
}

/// The valid edge states (stack spec §4.5): `active` serves, `sleeping`
/// parks through the wake hop, the rest answer branded pages from the
/// edge and never reach the fleet.
pub const PROJECT_STATES: &[&str] = &["active", "sleeping", "held", "suspended", "expired"];

/// Set a project's edge state. `active` drops the row: back to serving.
pub async fn set_project_state(
    pool: &SqlitePool,
    app_id: &str,
    state: &str,
    updated_by: &str,
) -> sqlx::Result<()> {
    if state == "active" {
        sqlx::query("DELETE FROM project_state WHERE app_id = ?")
            .bind(app_id)
            .execute(pool)
            .await?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO project_state (app_id, state, updated_at, updated_by) VALUES (?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET state = excluded.state, updated_at = excluded.updated_at, updated_by = excluded.updated_by",
    )
    .bind(app_id)
    .bind(state)
    .bind(now_iso())
    .bind(updated_by)
    .execute(pool)
    .await?;
    Ok(())
}

/// The edge-state writer for the public route: refused while a migration
/// fence is live, decided in the same statement as the write so a concurrent
/// quiesce and a state patch cannot interleave (the fence would otherwise be
/// overwritten after its own transaction committed). Returns whether the
/// write applied.
pub async fn set_project_state_guarded(
    pool: &SqlitePool,
    app_id: &str,
    state: &str,
    updated_by: &str,
) -> sqlx::Result<bool> {
    if state == "active" {
        let done = sqlx::query(
            "DELETE FROM project_state WHERE app_id = ? AND NOT EXISTS \
             (SELECT 1 FROM project_fence WHERE project_fence.app_id = ? AND state <> 'resumed')",
        )
        .bind(app_id)
        .bind(app_id)
        .execute(pool)
        .await?;
        // `active` may already be the state (no row): releasing nothing is a
        // successful no-op, but a live fence refuses.
        return Ok(done.rows_affected() > 0 || fence_inactive(pool, app_id).await?);
    }
    let done = sqlx::query(
        "INSERT INTO project_state (app_id, state, updated_at, updated_by) \
         SELECT ?, ?, ?, ? WHERE NOT EXISTS \
         (SELECT 1 FROM project_fence WHERE project_fence.app_id = ? AND state <> 'resumed') \
         ON CONFLICT(app_id) DO UPDATE SET state = excluded.state, updated_at = excluded.updated_at, updated_by = excluded.updated_by",
    )
    .bind(app_id)
    .bind(state)
    .bind(now_iso())
    .bind(updated_by)
    .bind(app_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// One project's browser-telemetry switch; ON when the project never set
/// one (the cloud default for projects created after this slice and,
/// deliberately, for older ones too).
pub async fn get_browser_telemetry(pool: &SqlitePool, app_id: &str) -> sqlx::Result<bool> {
    let row: Option<crate::models::ProjectBrowserTelemetryRow> = sqlx::query_as(
        "SELECT app_id, enabled, updated_at, updated_by FROM project_browser_telemetry WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.is_none_or(|r| r.enabled != 0))
}

/// Every explicit browser-telemetry switch row, for the route-table
/// push: projects absent here are ON by the `get_browser_telemetry`
/// default.
pub async fn list_browser_telemetry(
    pool: &SqlitePool,
) -> sqlx::Result<Vec<crate::models::ProjectBrowserTelemetryRow>> {
    sqlx::query_as("SELECT app_id, enabled, updated_at, updated_by FROM project_browser_telemetry")
        .fetch_all(pool)
        .await
}

/// Set a project's browser-telemetry switch. An explicit ON stores its row
/// too: the row is the record of the choice, and absent-means-on stays the
/// read for projects that never chose.
pub async fn set_browser_telemetry(
    pool: &SqlitePool,
    app_id: &str,
    enabled: bool,
    updated_by: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO project_browser_telemetry (app_id, enabled, updated_at, updated_by) VALUES (?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET enabled = excluded.enabled, updated_at = excluded.updated_at, updated_by = excluded.updated_by",
    )
    .bind(app_id)
    .bind(i64::from(enabled))
    .bind(now_iso())
    .bind(updated_by)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the project has no live migration fence (released rows count as
/// none).
async fn fence_inactive(pool: &SqlitePool, app_id: &str) -> sqlx::Result<bool> {
    let live: Option<(i64,)> =
        sqlx::query_as("SELECT 1 FROM project_fence WHERE app_id = ? AND state <> 'resumed'")
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    Ok(live.is_none())
}

/// Every project's edge policy (the table writer reads these once per
/// reconcile, next to the rate limits).
pub async fn list_project_edges(pool: &SqlitePool) -> sqlx::Result<Vec<ProjectEdge>> {
    sqlx::query_as::<_, ProjectEdge>(
        "SELECT app_id, index_policy, monthly_cap, month_used, month_window, updated_at FROM project_edge",
    )
    .fetch_all(pool)
    .await
}

/// One project's edge policy; defaults when it never set any. Generic over the
/// executor so a policy writer can read the current row inside its own write
/// transaction and merge onto it instead of onto a pre-lock snapshot.
pub async fn get_project_edge<'e, E>(db: E, app_id: &str) -> sqlx::Result<ProjectEdge>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let row = sqlx::query_as::<_, ProjectEdge>(
        "SELECT app_id, index_policy, monthly_cap, month_used, month_window, updated_at FROM project_edge WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(db)
    .await?;
    Ok(row.unwrap_or_else(|| ProjectEdge {
        app_id: app_id.to_string(),
        index_policy: "index".to_string(),
        monthly_cap: None,
        month_used: 0,
        month_window: String::new(),
        updated_at: now_iso(),
    }))
}

/// Replace a project's edge policy. All-default drops the row. A stale
/// `month_window` resets its count: the new window starts at zero. Generic
/// over the executor so a limits write can join the app limit and retention
/// rows in one transaction.
pub async fn set_project_edge<'e, E>(db: E, edge: &ProjectEdge) -> sqlx::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    if edge.index_policy == "index" && edge.monthly_cap.is_none() {
        sqlx::query("DELETE FROM project_edge WHERE app_id = ?")
            .bind(&edge.app_id)
            .execute(db)
            .await?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO project_edge (app_id, index_policy, monthly_cap, month_used, month_window, updated_at) VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET index_policy = excluded.index_policy, \
         monthly_cap = excluded.monthly_cap, month_used = excluded.month_used, month_window = excluded.month_window, updated_at = excluded.updated_at",
    )
    .bind(&edge.app_id)
    .bind(&edge.index_policy)
    .bind(edge.monthly_cap)
    .bind(edge.month_used)
    .bind(&edge.month_window)
    .bind(now_iso())
    .execute(db)
    .await?;
    Ok(())
}

/// Replace a project's retention overrides. `None` columns mean the platform
/// defaults. Generic over the executor so the create transaction and the
/// ordinary `PUT .../limits` writer persist the same row shape.
pub async fn set_project_retention<'e, E>(
    db: E,
    app_id: &str,
    log_retention_days: Option<i64>,
    backups_keep: Option<i64>,
) -> sqlx::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "INSERT INTO project_retention (app_id, log_retention_days, backups_keep, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT (app_id) DO UPDATE SET log_retention_days = excluded.log_retention_days, \
         backups_keep = excluded.backups_keep, updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(log_retention_days)
    .bind(backups_keep)
    .bind(now_iso())
    .execute(db)
    .await?;
    Ok(())
}

/// Advance only the derived monthly counter of one project's edge policy, and
/// only within the stored window: `MAX` keeps a retried or out-of-order pull
/// from moving the baseline backwards, and the statement never touches
/// `index_policy`/`monthly_cap`, so it cannot revert a policy change a
/// concurrent limits writer committed. Runs on the writer's executor (inside
/// the fence transaction).
pub async fn advance_month_used<'e, E>(
    db: E,
    app_id: &str,
    window: &str,
    month_used: i64,
) -> sqlx::Result<u64>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "UPDATE project_edge SET month_used = MAX(month_used, ?), updated_at = ? \
         WHERE app_id = ? AND month_window = ?",
    )
    .bind(month_used)
    .bind(now_iso())
    .bind(app_id)
    .bind(window)
    .execute(db)
    .await
    .map(|done| done.rows_affected())
}

/// Persist the edge's exact per-minute counts for the usage feed (stack
/// spec §4.7): at-most-once rows keyed by `(app_id, minute_ts)`, so a
/// retried pull never double-counts.
pub async fn record_edge_minutes(
    pool: &SqlitePool,
    app_id: &str,
    minutes: &[(String, i64)],
) -> sqlx::Result<()> {
    for (minute_ts, requests) in minutes {
        sqlx::query(
            "INSERT INTO edge_minute (app_id, minute_ts, requests) VALUES (?, ?, ?) \
             ON CONFLICT(app_id, minute_ts) DO UPDATE SET requests = excluded.requests",
        )
        .bind(app_id)
        .bind(minute_ts)
        .bind(requests)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Latest minute the edge counted a request for one project (adapter gap
/// G-activity): the lexicographic max of `edge_minute.minute_ts`, which is
/// the latest minute because stamps are zero-padded UTC
/// (`%Y-%m-%dT%H:%MZ`). `None` when the edge never counted a request.
pub async fn last_edge_minute(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Option<String>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT MAX(minute_ts) FROM edge_minute WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(ts,)| ts))
}

/// Batch form of [`last_edge_minute`] for project lists: one query for the
/// page, keyed by app id. Projects without an `edge_minute` row are absent
/// from the map, never `NULL`-valued.
pub async fn last_edge_minutes(
    pool: &SqlitePool,
    app_ids: &[String],
) -> sqlx::Result<std::collections::HashMap<String, String>> {
    let mut out = std::collections::HashMap::new();
    for chunk in app_ids.chunks(200) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT app_id, MAX(minute_ts) FROM edge_minute WHERE app_id IN ({placeholders}) GROUP BY app_id"
        );
        let mut query = sqlx::query_as::<_, (String, Option<String>)>(sqlx::AssertSqlSafe(sql));
        for id in chunk {
            query = query.bind(id);
        }
        for (app_id, ts) in query.fetch_all(pool).await? {
            if let Some(ts) = ts {
                out.insert(app_id, ts);
            }
        }
    }
    Ok(out)
}

/// The running month window (`YYYY-MM`) the table writer bills caps to.
pub fn current_month_window() -> String {
    chrono::Utc::now().format("%Y-%m").to_string()
}

/// Insert a one-time look-token mint. The hash is the whole secret: raw
/// tokens never touch the database.
pub async fn insert_look_token(
    pool: &SqlitePool,
    token_hash: &str,
    app_id: &str,
    expires_at: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO look_tokens (token_hash, app_id, expires_at, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(token_hash)
    .bind(app_id)
    .bind(expires_at)
    .bind(now_iso())
    .execute(pool)
    .await?;
    Ok(())
}

/// A project's live look tokens (unexpired and unspent) for the table
/// writer, as `(hash, expires_unix)` pairs.
pub async fn list_active_look_tokens(
    pool: &SqlitePool,
    app_id: &str,
    now: &str,
) -> sqlx::Result<Vec<(String, i64)>> {
    let rows = sqlx::query_as::<_, LookTokenRow>(
        "SELECT token_hash, app_id, expires_at, used_at, created_at FROM look_tokens \
         WHERE app_id = ? AND used_at IS NULL AND expires_at > ?",
    )
    .bind(app_id)
    .bind(now)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let expires = chrono::DateTime::parse_from_rfc3339(&row.expires_at)
            .map(|dt| dt.timestamp())
            .unwrap_or(0);
        out.push((row.token_hash, expires));
    }
    Ok(out)
}

/// Mark look tokens used once the edge reports admitting them, and drop
/// expired rows. Idempotent: a retried counts pull re-marks the same set.
pub async fn mark_look_tokens_used(pool: &SqlitePool, hashes: &[String]) -> sqlx::Result<()> {
    let now = now_iso();
    for hash in hashes {
        sqlx::query("UPDATE look_tokens SET used_at = ? WHERE token_hash = ? AND used_at IS NULL")
            .bind(&now)
            .bind(hash)
            .execute(pool)
            .await?;
    }
    sqlx::query("DELETE FROM look_tokens WHERE expires_at <= ?")
        .bind(&now)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn add_domain(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
    status: DomainStatus,
    token: &str,
    verified_at: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO app_domain (app_id, hostname, status, token, verified_at, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(app_id)
    .bind(hostname)
    .bind(status)
    .bind(token)
    .bind(verified_at)
    .bind(now_iso())
    .execute(pool)
    .await
    .map(|_| ())
}

/// How a `verify` ended. The service maps each to the same answer it gave
/// before the state was named: `Verified` pushes the edge, `AlreadyVerified`
/// lists, `RivalWon` is a 409, `Gone` a 404.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// The pending row flipped to verified (and rival pending rows dropped).
    Verified,
    /// The row was already verified when the flip ran.
    AlreadyVerified,
    /// Another app's verified row exists: the partial unique index refused.
    RivalWon,
    /// No pending claim left to flip (removed, or dropped by a rival).
    Gone,
}

/// Whether a SQLite failure is a unique-constraint violation — the shape a
/// lost verification race takes when the partial unique index refuses the
/// second verified row. Detected structurally through sqlx's error kind, so
/// the message text never matters.
fn rival_won(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .is_some_and(|e| e.is_unique_violation())
}

/// Flip this app's pending claim for `hostname` to verified, and drop every
/// other app's *pending* claim for it in the same transaction: the first to
/// prove ownership wins, and the losers' rows vanish so their panels stop
/// offering a proof that can never succeed. The partial unique index on
/// verified rows is the arbiter, so two apps verifying at once cannot both
/// win no matter how their transactions interleave; a unique violation is a
/// `RivalWon`, not a 500.
pub async fn verify_domain(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
) -> sqlx::Result<VerifyOutcome> {
    let mut tx = pool.begin().await?;
    let flipped = sqlx::query(
        "UPDATE app_domain SET status = ?, verified_at = ? WHERE app_id = ? AND hostname = ? AND status = ?",
    )
    .bind(DomainStatus::Verified)
    .bind(now_iso())
    .bind(app_id)
    .bind(hostname)
    .bind(DomainStatus::Pending)
    .execute(&mut *tx)
    .await;
    let flipped = match flipped {
        Ok(done) => done.rows_affected(),
        Err(e) if rival_won(&e) => {
            tx.rollback().await?;
            return Ok(VerifyOutcome::RivalWon);
        }
        Err(e) => return Err(e),
    };
    if flipped == 0 {
        tx.rollback().await?;
        return outcome_of_existing_claim(pool, app_id, hostname).await;
    }
    sqlx::query("DELETE FROM app_domain WHERE hostname = ? AND app_id != ? AND status = ?")
        .bind(hostname)
        .bind(app_id)
        .bind(DomainStatus::Pending)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(VerifyOutcome::Verified)
}

/// Why the flip applied no rows: the claim is already verified, or it is
/// gone (removed, or a rival's verify dropped our pending row).
async fn outcome_of_existing_claim(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
) -> sqlx::Result<VerifyOutcome> {
    match domain_claim(pool, app_id, hostname).await? {
        Some(claim) if claim.is_verified() => Ok(VerifyOutcome::AlreadyVerified),
        _ => Ok(VerifyOutcome::Gone),
    }
}

pub async fn remove_domain(pool: &SqlitePool, app_id: &str, hostname: &str) -> sqlx::Result<u64> {
    let res = sqlx::query("DELETE FROM app_domain WHERE app_id = ? AND hostname = ?")
        .bind(app_id)
        .bind(hostname)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Apps a given owner already has. The per-account quota is enforced here so
/// an API key cannot slip past the UI's check.
pub async fn count_apps_for_user(pool: &SqlitePool, user_id: &str) -> sqlx::Result<i64> {
    let rows: Vec<(i64,)> = sqlx::query_as("SELECT count(*) FROM app WHERE user_id = ?")
        .bind(user_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|(n,)| n).next().unwrap_or(0))
}

/// Everything a new app row needs. A struct keeps the call sites readable now
/// that the owner is part of the row.
pub struct NewApp<'a> {
    pub name: &'a str,
    pub slug: &'a str,
    pub user_id: &'a str,
    pub subdomain: &'a str,
    pub listen: i64,
    pub internal: i64,
}

pub async fn create_app(
    pool: &SqlitePool,
    cfg: &crate::config::Config,
    new: NewApp<'_>,
) -> sqlx::Result<App> {
    create_app_with_pending(pool, cfg, new, None).await
}

/// The in-flight create identity written in the same transaction as the app
/// row: enough for a same-key retry (after a crash or a dropped caller) to
/// finish that exact project instead of adopting another.
pub struct NewCreatePending<'a> {
    pub idem_key: &'a str,
    pub principal_id: &'a str,
    pub body_hash: &'a str,
}

/// A transfer-destination write embargo written in the create transaction.
/// The generic kind keeps the primitive reusable; the first kind is the
/// `/api/v1` transfer destination.
pub struct NewWriteEmbargo<'a> {
    pub kind: &'a str,
    pub operation_key: &'a str,
    pub generation: &'a str,
}

/// The initial per-app limits a create asks for, validated by
/// `service::limits::validate_set` before any row exists. Persisted in the
/// same transaction as the app row: a transfer-destination create commits
/// held/stopped, its embargo, and this policy together, so it never has to
/// pass the ordinary limits fence (which correctly refuses an embargoed
/// project). The index policy is normalized to `index`/`noindex`.
#[derive(Debug, Clone)]
pub struct NewLimits {
    pub client_rpm: Option<i64>,
    pub app_rpm: Option<i64>,
    pub memory_mb: Option<i64>,
    pub cpu_max_percent: Option<i64>,
    pub pids_max: Option<i64>,
    pub sleep_after_s: Option<i64>,
    pub monthly_cap: Option<i64>,
    pub index_policy: String,
    pub log_retention_days: Option<i64>,
    pub backups_keep: Option<i64>,
}

/// Like [`create_app`], but when `pending` is set the app row and its
/// in-flight create identity commit together, so the row can never exist
/// without a name a retry can reconcile against.
pub async fn create_app_with_pending(
    pool: &SqlitePool,
    cfg: &crate::config::Config,
    new: NewApp<'_>,
    pending: Option<&NewCreatePending<'_>>,
) -> sqlx::Result<App> {
    create_app_with_pending_and_state(pool, cfg, new, pending, None, None).await
}

/// The desire a project created in `initial_state` must carry from its very
/// first committed row. `held`, `suspended` and `expired` answer a state page
/// and never run a fleet; `active` and `sleeping` keep the normal running
/// desire (a sleeping project is woken through the edge).
pub fn desired_for_initial_state(initial_state: Option<&str>) -> DesiredState {
    match initial_state {
        Some("held") | Some("suspended") | Some("expired") => DesiredState::Stopped,
        _ => DesiredState::Running,
    }
}

/// [`create_app_with_pending`] with the requested initial edge state written
/// in the same transaction as the app row. No observer can see the project
/// default-active before its policy lands, and a failure in any statement
/// rolls the whole create back.
pub async fn create_app_with_pending_and_state(
    pool: &SqlitePool,
    cfg: &crate::config::Config,
    new: NewApp<'_>,
    pending: Option<&NewCreatePending<'_>>,
    initial_state: Option<&str>,
    embargo: Option<&NewWriteEmbargo<'_>>,
) -> sqlx::Result<App> {
    create_app_initial(pool, cfg, new, pending, initial_state, embargo, None).await
}

/// [`create_app_with_pending_and_state`] with the create body's initial
/// limits written in the same transaction. The app row, its edge state, its
/// transfer embargo, the in-flight create identity, and the limit/edge/
/// retention rows commit or roll back together, so an observer can never see
/// a project with only part of the policy it was created with.
pub async fn create_app_initial(
    pool: &SqlitePool,
    cfg: &crate::config::Config,
    new: NewApp<'_>,
    pending: Option<&NewCreatePending<'_>>,
    initial_state: Option<&str>,
    embargo: Option<&NewWriteEmbargo<'_>>,
    initial_limits: Option<&NewLimits>,
) -> sqlx::Result<App> {
    let id = new_id();
    let ts = now_iso();
    let desired = desired_for_initial_state(initial_state);
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"INSERT INTO app (
            id, slug, name, user_id, status, subdomain, git_prefix, fleet_bucket,
            listen_port, internal_port, desired_state, created_at, updated_at
          ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
    )
    .bind(&id)
    .bind(new.slug)
    .bind(new.name)
    .bind(new.user_id)
    .bind(AppStatus::Provisioned.as_str())
    .bind(new.subdomain)
    .bind(crate::config::Config::git_prefix(new.slug))
    .bind(cfg.fleets_uri(new.slug))
    .bind(new.listen)
    .bind(new.internal)
    .bind(desired.as_str())
    .bind(&ts)
    .bind(&ts)
    .execute(&mut *tx)
    .await?;
    // `active` is the absence of a row. Every other state commits beside the
    // app row, so the default-active read can never win the race.
    if let Some(state) = initial_state.filter(|state| *state != "active") {
        sqlx::query(
            "INSERT INTO project_state (app_id, state, updated_at, updated_by) \
             VALUES (?, ?, ?, '')",
        )
        .bind(&id)
        .bind(state)
        .bind(&ts)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(embargo) = embargo {
        sqlx::query(
            "INSERT INTO project_write_embargo \
             (app_id, kind, generation, operation_key, phase, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'quarantine', ?, ?)",
        )
        .bind(&id)
        .bind(embargo.kind)
        .bind(embargo.generation)
        .bind(embargo.operation_key)
        .bind(&ts)
        .bind(&ts)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(pending) = pending {
        sqlx::query(
            "INSERT INTO project_create_pending \
             (idem_key, project_id, principal_id, body_hash, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(pending.idem_key)
        .bind(&id)
        .bind(pending.principal_id)
        .bind(pending.body_hash)
        .bind(&ts)
        .execute(&mut *tx)
        .await?;
    }
    // The create body's initial limit policy lands with the app row. This is
    // the only policy write a create makes: the ordinary `limits::set` path
    // stays behind the fence, so an embargoed destination could never apply
    // its limits after the fact.
    if let Some(limits) = initial_limits {
        set_app_limit(
            &mut *tx,
            &AppLimit {
                app_id: id.clone(),
                client_rpm: limits.client_rpm,
                app_rpm: limits.app_rpm,
                memory_mb: limits.memory_mb,
                cpu_max_percent: limits.cpu_max_percent,
                pids_max: limits.pids_max,
                sleep_after_s: limits.sleep_after_s,
            },
        )
        .await?;
        set_project_edge(
            &mut *tx,
            &ProjectEdge {
                app_id: id.clone(),
                index_policy: limits.index_policy.clone(),
                monthly_cap: limits.monthly_cap,
                month_used: 0,
                month_window: current_month_window(),
                updated_at: ts.clone(),
            },
        )
        .await?;
        set_project_retention(
            &mut *tx,
            &id,
            limits.log_retention_days,
            limits.backups_keep,
        )
        .await?;
    }
    tx.commit().await?;
    get_app(pool, &id)
        .await
        .map(|app| app.ok_or(sqlx::Error::RowNotFound))?
}

/// The in-flight create identity one idempotency key names:
/// `(project_id, principal_id, body_hash)`. `None` means nothing is being
/// created under that key.
pub async fn get_create_pending(
    pool: &SqlitePool,
    idem_key: &str,
) -> sqlx::Result<Option<(String, String, String)>> {
    sqlx::query_as(
        "SELECT project_id, principal_id, body_hash FROM project_create_pending \
         WHERE idem_key = ?",
    )
    .bind(idem_key)
    .fetch_optional(pool)
    .await
}

/// Drop one in-flight identity, but only when it still names this project:
/// a converged retry must never clear another project's pending row.
pub async fn delete_create_pending(
    pool: &SqlitePool,
    idem_key: &str,
    project_id: &str,
) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM project_create_pending WHERE idem_key = ? AND project_id = ?")
        .bind(idem_key)
        .bind(project_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Owner start/stop. Either way the app is no longer asleep, and a start
/// resets the idle clock so a manually started app gets a full window before
/// the sleep sweep may park it again (SPEC, Scale to zero).
pub async fn patch_app_desired(
    pool: &SqlitePool,
    id: &str,
    desired: DesiredState,
) -> sqlx::Result<()> {
    let now = now_iso();
    sqlx::query(
        r#"UPDATE app SET desired_state = ?, asleep_since = NULL,
           woke_at = CASE WHEN ? = 'running' THEN ? ELSE woke_at END,
           updated_at = ? WHERE id = ?"#,
    )
    .bind(desired.as_str())
    .bind(desired.as_str())
    .bind(&now)
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The operator's desired-state writer: a start is refused while a migration
/// fence is live, decided in the same statement as the update (a competing
/// quiesce cannot be overwritten after its transaction commits). Stops are
/// always allowed — a fence itself stops the intent, and an operator stop is
/// strictly safer. Returns whether the write applied.
pub async fn patch_app_desired_guarded(
    pool: &SqlitePool,
    id: &str,
    desired: DesiredState,
) -> sqlx::Result<bool> {
    let now = now_iso();
    let mut sql = String::from(
        "UPDATE app SET desired_state = ?, asleep_since = NULL, \
         woke_at = CASE WHEN ? = 'running' THEN ? ELSE woke_at END, updated_at = ? WHERE id = ?",
    );
    if desired == DesiredState::Running {
        sql.push_str(
            " AND NOT EXISTS (SELECT 1 FROM project_fence \
             WHERE project_fence.app_id = app.id AND state <> 'resumed')",
        );
    }
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(desired.as_str())
        .bind(desired.as_str())
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Park an app (scale to zero): flag it asleep and show `sleeping`, in one
/// statement whose `status IN (…)` is [`AppStatus::Sleeping`]'s predecessor
/// list — a fleet that is not `running` cannot be parked, and the timestamp
/// and the badge can never disagree. Returns whether the park applied.
pub async fn set_app_asleep(pool: &SqlitePool, id: &str) -> sqlx::Result<StatusWrite> {
    let now = now_iso();
    let sql = format!(
        "UPDATE app SET asleep_since = ?, status = ?, updated_at = ? \
         WHERE id = ? AND status IN ({})",
        status_list(AppStatus::Sleeping.predecessors())
    );
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&now)
        .bind(AppStatus::Sleeping.as_str())
        .bind(&now)
        .bind(id)
        .execute(pool)
        .await?;
    if done.rows_affected() > 0 {
        return Ok(StatusWrite::Applied);
    }
    let current: Option<(AppStatus,)> = sqlx::query_as("SELECT status FROM app WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(StatusWrite::Refused {
        current: current
            .map(|(status,)| status)
            .unwrap_or(AppStatus::Pending),
    })
}

/// Wake an app: clear the flag and restart the idle clock. `status` is set
/// by whoever spawns the fleet (wake handler or reconcile).
pub async fn set_app_awake(pool: &SqlitePool, id: &str) -> sqlx::Result<()> {
    let now = now_iso();
    sqlx::query("UPDATE app SET asleep_since = NULL, woke_at = ?, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn rename_app(
    pool: &SqlitePool,
    id: &str,
    name: &str,
    slug: &str,
    subdomain: &str,
    git_prefix: &str,
    fleet_bucket: &str,
) -> sqlx::Result<()> {
    // The mint fence: `credentials::ensure` validates its scope's prefix and
    // inserts the key row under this same lock. A mint that already passed its
    // check would otherwise insert a live key for the old prefix after this
    // write committed — and after the rename's revoke pass — leaving a key on
    // a prefix the app no longer owns. Holding it here (callers order it after
    // `AppLock` and the slug guards) makes the two atomic.
    let _fence = super::mutate_fence().await;
    let done = sqlx::query(
        r#"UPDATE app SET name = ?, slug = ?, subdomain = ?,
           git_prefix = ?, fleet_bucket = ?, updated_at = ? WHERE id = ?"#,
    )
    .bind(name)
    .bind(slug)
    .bind(subdomain)
    .bind(git_prefix)
    .bind(fleet_bucket)
    .bind(now_iso())
    .bind(id)
    .execute(pool)
    .await?;
    // The row can be gone when a delete committed between the caller's read and
    // this write (a rename and a delete claim the same app): an "applied" write
    // that touched nothing would let the caller report a move it never made.
    if done.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

/// Update only the display name. A rename that changes no slug must never
/// write the whole row from a row read earlier: a concurrent slug rename that
/// landed in between would be reverted to the stale slug/prefix.
pub async fn rename_app_name(pool: &SqlitePool, id: &str, name: &str) -> sqlx::Result<()> {
    let done = sqlx::query("UPDATE app SET name = ?, updated_at = ? WHERE id = ?")
        .bind(name)
        .bind(now_iso())
        .bind(id)
        .execute(pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

/// Update only the slug-derived columns. A slug move that was not asked to
/// change the name must never write it: a name-only rename can commit while
/// the move runs (it needs no deploy claim), and carrying the name read before
/// the move back over that write would undo it (review finding, 2026-11-12).
pub async fn rename_app_slug(
    pool: &SqlitePool,
    id: &str,
    slug: &str,
    subdomain: &str,
    git_prefix: &str,
    fleet_bucket: &str,
) -> sqlx::Result<()> {
    // Same mint fence as `rename_app`: a key minted for the old prefix must
    // not land after this write.
    let _fence = super::mutate_fence().await;
    let done = sqlx::query(
        r#"UPDATE app SET slug = ?, subdomain = ?, git_prefix = ?,
           fleet_bucket = ?, updated_at = ? WHERE id = ?"#,
    )
    .bind(slug)
    .bind(subdomain)
    .bind(git_prefix)
    .bind(fleet_bucket)
    .bind(now_iso())
    .bind(id)
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

/// Rewrite app subdomains whose base is a local domain other than the
/// configured one. The slug is identity and the subdomain is derived
/// (`{slug}.{base}`), so a dev install that moved from `localhost` to
/// `noite.localhost` would otherwise keep linking to `test.localhost` — a host
/// the edge no longer serves. Rows whose suffix is not a local domain are left
/// alone: changing a public base is the operator's call, and `crate::transfer::rename` is
/// the supported path there. Returns how many rows were rewritten.
pub async fn rebind_local_subdomains(pool: &SqlitePool, base_domain: &str) -> sqlx::Result<u64> {
    let rows: Vec<(String, String, String)> = sqlx::query_as("SELECT id, slug, subdomain FROM app")
        .fetch_all(pool)
        .await?;
    let mut rewritten = 0_u64;
    for (id, slug, subdomain) in rows {
        let subdomain = subdomain.trim();
        let wanted = format!("{}.{}", slug, base_domain.trim());
        if subdomain == wanted {
            continue;
        }
        let stale_base = subdomain
            .split_once('.')
            .map(|(_, rest)| rest)
            .unwrap_or("");
        if !is_local_domain(stale_base) {
            continue;
        }
        sqlx::query("UPDATE app SET subdomain = ?, updated_at = ? WHERE id = ?")
            .bind(&wanted)
            .bind(now_iso())
            .bind(&id)
            .execute(pool)
            .await?;
        rewritten += 1;
    }
    Ok(rewritten)
}

/// Hard-delete an app row and record what the delete still owes, in one
/// transaction.
///
/// Four writes, all or nothing:
/// - the divert holds and recorded worker attempts this app owns (no FK, so
///   the cascade would miss them) — first, while their deployment ids still
///   resolve to this app;
/// - `DELETE FROM app` (its environments/deploys cascade);
/// - `INSERT INTO app_purge` — the durable tombstone [`crate::transfer::purge`]
///   resumes at boot and on the reconcile loop. Before it, the wipe lived
///   only in the process, so a crash, an S3 failure or a wipe stopped by a
///   re-create that then aborted left the tenant's bucket data behind with
///   nothing to retry it. The app's `build_uid` rides along: the row delete
///   frees the uid, but its `builds/<slug>` and `cache/<slug>` trees stay
///   owned by it until the wipe removes them, so the allocator reserves it
///   from the tombstone
///   ([`crate::db::alloc::ensure_app_build_uid`]) — otherwise a new app's
///   first build could run as the uid that still owns another tenant's files
///   (merge-group e2e, 2026-11-12);
/// - the app's and its environments' scoped keys `revoking`. The slug is
///   free once this returns, so a still-`live` row would keep handing a
///   valid key to the old owner after a new app took the same prefix
///   (review finding, 2026-11-12). Only the row state changes here; the
///   store-side revoke is the background sweep's job and retries.
///
/// `BEGIN IMMEDIATE`, not a deferred begin: this transaction reads the
/// slug (and the uid it must reserve) before it writes, and a deferred
/// transaction that reads first then writes is refused the moment another
/// connection commits in between — `SQLITE_BUSY_SNAPSHOT`, reported as
/// `database is locked` and *not* retried by `busy_timeout`, because the
/// connection's read snapshot is already stale. It is the only
/// read-before-write transaction on a pool other tasks share (`connect`'s
/// schema apply reads first too, but on a pool nothing else holds yet). A
/// delete always runs next to the previous delete's background wipe (its
/// tombstone clear), so that interleaving is routine rather than rare:
/// it flaked `api::tests::apps_delete_agrees` in CI. Taking the write lock
/// up front makes a concurrent writer wait (through the connection's
/// `busy_timeout`) instead of making this transaction fail, and the row is
/// read after the lock, so the snapshot it sees is the one it deletes.
///
/// It also holds the mint fence itself ([`super::credentials::mutate_fence`]),
/// so there is no unfenced delete to call: a mint for this app either commits
/// its row first (marked `revoking` below, swept by the caller) or starts
/// after the row is gone and refuses.
pub async fn delete_app(pool: &SqlitePool, id: &str) -> sqlx::Result<()> {
    let _fence = super::credentials::mutate_fence().await;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(String, Option<i64>)> =
        sqlx::query_as("SELECT slug, build_uid FROM main.app WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    // The unified targets cascade, but the divert holds and recorded worker
    // attempts reference the app without an FK: remove them before the row
    // (and its cascading targets) goes away, while their deployment ids
    // still resolve to this app. Afterwards the deployments are gone and
    // the rows would orphan forever.
    crate::deployment_target::delete_app_attempt_rows_for(&mut tx, id).await?;
    // Commit idempotency receipts key on the project id with no FK (like the
    sqlx::query("DELETE FROM main.commit_idempotency WHERE project_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // Build-check receipts and their idempotency keys key on the project id
    // with no FK: a deleted project must not leave them behind. Their pinned
    // S3 inputs are removed by the slug wipe (`build-checks/<slug>/`).
    sqlx::query("DELETE FROM main.project_build WHERE project_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM main.build_idempotency WHERE project_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // Transfer import claims key on the destination project id with no FK.
    // A deleted project must not leave a `running`/`failed` claim behind that
    // a later project could never see or clear.
    sqlx::query("DELETE FROM main.transfer_import WHERE project_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // Void upload metadata keys on the project id (or its deployment ids)
    // with no FK: a deleted project must not leave upload rows, pins,
    // original-sources rows or blob references behind. The CAS GC also
    // sweeps any residue, but clearing them here lets the delete's own
    // CAS-prefix wipe be the fast path.
    sqlx::query("DELETE FROM main.void_project WHERE app_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM main.void_upload WHERE project_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM main.void_worker_store_staging WHERE project_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM main.void_cas_usage WHERE project_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM main.void_cas_pin WHERE object_key LIKE ? OR object_key LIKE ?")
        .bind(format!("void-uploads/cas/w/{id}/%"))
        .bind(format!("void-uploads/cas/a/{id}/%"))
        .execute(&mut *tx)
        .await?;
    let targets_present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'target_deployment'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if targets_present > 0 {
        for sql in [
            "DELETE FROM main.void_deploy_event WHERE deployment_id IN ( \
               SELECT td.id FROM target_deployment td \
               JOIN deployment_target t ON t.id = td.target_id WHERE t.app_id = ?)",
            "DELETE FROM main.void_deployment_meta WHERE deployment_id IN ( \
               SELECT td.id FROM target_deployment td \
               JOIN deployment_target t ON t.id = td.target_id WHERE t.app_id = ?)",
            "DELETE FROM main.void_original_sources WHERE deployment_id IN ( \
               SELECT td.id FROM target_deployment td \
               JOIN deployment_target t ON t.id = td.target_id WHERE t.app_id = ?)",
        ] {
            sqlx::query(sql).bind(id).execute(&mut *tx).await?;
        }
        sqlx::query(
            "DELETE FROM main.void_deployment_blob WHERE project_id = ? OR deployment_id IN ( \
               SELECT td.id FROM target_deployment td \
               JOIN deployment_target t ON t.id = td.target_id WHERE t.app_id = ?)",
        )
        .bind(id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM main.void_deployment_blob WHERE project_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM main.app WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if let Some((slug, build_uid)) = row {
        sqlx::query(
            "INSERT OR REPLACE INTO main.app_purge (app_id, slug, created_at, build_uid) \
             VALUES (?, ?, datetime('now'), ?)",
        )
        .bind(id)
        .bind(&slug)
        .bind(build_uid)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE main.scoped_credential SET state = ?, updated_at = datetime('now') \
             WHERE app_id = ? AND state = ?",
        )
        .bind(super::credentials::ScopedCredentialState::Revoking)
        .bind(id)
        .bind(super::credentials::ScopedCredentialState::Live)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Every pending wipe's slug, oldest first. One row per deleted app id, but
/// the wipe is per slug, so the slug is what a pass needs.
pub async fn pending_purges(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT slug FROM main.app_purge ORDER BY created_at, app_id")
        .fetch_all(pool)
        .await
}

/// Every existing app id: the CI cache sweep keeps the volumes these own and
/// removes the rest.
pub async fn app_ids(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT id FROM main.app")
        .fetch_all(pool)
        .await
}

/// Drop every tombstone for `slug`: a wipe of its prefixes finished while no
/// app row owned it, so all of them are satisfied (one slug can carry more
/// than one when a freed slug was re-created and deleted again).
///
/// Test-only: production paths clear through
/// [`crate::transfer::purge::clear_purges_if_no_rename`], which also keeps a
/// tombstone whose app still has an unfinished rename.
#[cfg(test)]
pub async fn clear_app_purges(pool: &SqlitePool, slug: &str) -> sqlx::Result<u64> {
    let done = sqlx::query("DELETE FROM main.app_purge WHERE slug = ?")
        .bind(slug)
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}

/// The app ids behind the tombstones of `slug`: one slug can carry several
/// when it was freed, re-created and deleted again.
pub async fn purge_app_ids(pool: &SqlitePool, slug: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT app_id FROM main.app_purge WHERE slug = ? ORDER BY created_at")
        .bind(slug)
        .fetch_all(pool)
        .await
}

/// Drop every tombstone of one deleted app, whatever slug it names. Only
/// [`crate::transfer::purge::clear_purges_if_no_rename`] calls it, after the
/// slug's wipe finished and no unfinished rename of the app holds its uid.
pub async fn clear_app_purges_for_app(pool: &SqlitePool, app_id: &str) -> sqlx::Result<u64> {
    let done = sqlx::query("DELETE FROM main.app_purge WHERE app_id = ?")
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}

/// The one writer of `app.status` (the machine is
/// [`crate::models::AppStatus`]). The statement carries the transition table
/// as `status IN (<legal predecessors>)`, so an illegal move is refused by
/// SQLite in the same write, not checked in Rust and then raced; and every
/// guard the caller asked for ([`WriteGuard`]) rides the same statement.
///
/// A refused write is reported back with the row's current status, never
/// silently ignored — that is what makes a second stop, a late deploy log or
/// a retry of a live import visible to its caller instead of rewriting the
/// row.
pub async fn write_app_status(
    pool: &SqlitePool,
    id: &str,
    next: AppStatus,
    last_error: Option<&str>,
    last_sha: Option<&str>,
    guard: WriteGuard,
) -> sqlx::Result<StatusWrite> {
    let predecessors = match guard {
        WriteGuard::From(states) => states,
        _ => next.predecessors(),
    };
    let mut sql = format!(
        "UPDATE app SET status = ?, last_error = ?, \
         last_deploy_sha = COALESCE(?, last_deploy_sha), updated_at = ? \
         WHERE id = ? AND status IN ({})",
        status_list(predecessors)
    );
    if guard == WriteGuard::Wanted {
        sql.push_str(" AND desired_state = 'running'");
    }
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(next.as_str())
        .bind(last_error)
        .bind(last_sha)
        .bind(now_iso())
        .bind(id)
        .execute(pool)
        .await?;
    if done.rows_affected() > 0 {
        return Ok(StatusWrite::Applied);
    }
    let current: Option<(AppStatus,)> = sqlx::query_as("SELECT status FROM app WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(StatusWrite::Refused {
        current: current
            .map(|(status,)| status)
            .unwrap_or(AppStatus::Pending),
    })
}

/// `'a', 'b'` for a `status IN (…)` clause. The values come from a status
/// enum's own `as_str`, never from caller input.
pub(crate) fn status_list<T: crate::models::PersistedStatus>(states: &[T]) -> String {
    states
        .iter()
        .map(|status| format!("'{}'", status.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Record a deploy's sha without touching the observed status: a deploy that
/// lands while the app is stopped still counts for tip dedup, but must not
/// flip the status back to running.
pub async fn record_app_deploy_sha(pool: &SqlitePool, id: &str, sha: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE app SET last_deploy_sha = COALESCE(?, last_deploy_sha), updated_at = ? WHERE id = ?")
        .bind(sha)
        .bind(now_iso())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db::connect;
    use crate::models::DesiredState;

    async fn insert_app(pool: &SqlitePool, id: &str, slug: &str, subdomain: &str) {
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(id)
        .bind(slug)
        .bind(slug)
        .bind(subdomain)
        .bind(format!("git/{slug}/"))
        .bind(format!("s3://noite/fleets/{slug}"))
        .execute(pool)
        .await
        .expect("insert app");
    }

    /// A dev install that changed its base domain keeps coherent links; a
    /// public base is the operator's to change, so those rows are untouched.
    #[tokio::test]
    async fn rebind_moves_local_subdomains_only_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("noite-rebind-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", dir.display());
        let pool = connect(&url).await.expect("connect");

        insert_app(&pool, "a", "test", "test.localhost").await;
        insert_app(&pool, "b", "keep", "keep.noite.now").await;
        insert_app(&pool, "c", "old", "old.noite.local").await;

        let rewritten = rebind_local_subdomains(&pool, "noite.localhost")
            .await
            .expect("rebind");
        assert_eq!(rewritten, 2, "the two local bases move");

        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT slug, subdomain FROM app ORDER BY slug")
                .fetch_all(&pool)
                .await
                .expect("read back");
        assert_eq!(
            rows,
            vec![
                ("keep".to_string(), "keep.noite.now".to_string()),
                ("old".to_string(), "old.noite.localhost".to_string()),
                ("test".to_string(), "test.noite.localhost".to_string()),
            ]
        );

        let again = rebind_local_subdomains(&pool, "noite.localhost")
            .await
            .expect("rebind again");
        assert_eq!(again, 0, "nothing left to rewrite");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A stop racing a status flip wins: the conditional write only lands
    /// while the app still wants to run (and reports it), the sha still
    /// records for tip dedup, and a missing row is a quiet no-op.
    #[tokio::test]
    async fn status_flips_only_while_wanted_and_sha_always_records() {
        let pool = connect("sqlite::memory:").await.expect("memory db");
        insert_app(&pool, "a", "a", "a.localhost").await;
        write_app_status(
            &pool,
            "a",
            AppStatus::Deploying,
            None,
            None,
            WriteGuard::Table,
        )
        .await
        .expect("deploying");
        record_app_deploy_sha(&pool, "a", "abc123")
            .await
            .expect("sha");
        patch_app_desired(&pool, "a", DesiredState::Stopped)
            .await
            .expect("stop");

        let flipped = write_app_status(
            &pool,
            "a",
            AppStatus::Running,
            None,
            None,
            WriteGuard::Wanted,
        )
        .await
        .expect("stopped flip");
        assert!(
            !flipped.is_applied(),
            "a stop in the window wins over running"
        );
        let failed = write_app_status(
            &pool,
            "a",
            AppStatus::Failed,
            Some("boom"),
            None,
            WriteGuard::Wanted,
        )
        .await
        .expect("stopped fail");
        assert!(
            !failed.is_applied(),
            "a stop in the window wins over failed"
        );

        let app = get_app(&pool, "a").await.expect("get").expect("row");
        assert_eq!(app.status, AppStatus::Deploying);
        assert_eq!(app.last_deploy_sha.as_deref(), Some("abc123"));
        assert_eq!(app.last_error, None);

        let gone = write_app_status(
            &pool,
            "nope",
            AppStatus::Running,
            None,
            None,
            WriteGuard::Wanted,
        )
        .await
        .expect("missing");
        assert!(!gone.is_applied(), "a deleted row is a quiet no-op");
    }

    /// An import failure is not a dead end: a push can deploy an app whose
    /// import failed, so `error -> building -> running` must be legal (it used
    /// to be refused, leaving a live app badged `error` forever).
    #[tokio::test]
    async fn a_failed_import_can_still_deploy_to_running() {
        let pool = connect("sqlite::memory:").await.expect("memory db");
        insert_app(&pool, "a", "a", "a.localhost").await;
        write_app_status(
            &pool,
            "a",
            AppStatus::Importing,
            None,
            None,
            WriteGuard::Table,
        )
        .await
        .expect("importing");
        let failed = write_app_status(
            &pool,
            "a",
            AppStatus::Error,
            Some("clone failed"),
            None,
            WriteGuard::Table,
        )
        .await
        .expect("import failed");
        assert!(failed.is_applied());
        let building = write_app_status(
            &pool,
            "a",
            AppStatus::Building,
            None,
            None,
            WriteGuard::Table,
        )
        .await
        .expect("deploy starts");
        assert!(
            building.is_applied(),
            "a deploy of an import-failed app must not be refused"
        );
        let live = write_app_status(
            &pool,
            "a",
            AppStatus::Running,
            None,
            Some("abc1234"),
            WriteGuard::Wanted,
        )
        .await
        .expect("deploy live");
        assert!(live.is_applied());
        assert_eq!(
            get_app(&pool, "a").await.expect("get").expect("row").status,
            AppStatus::Running
        );
    }

    /// The transition table is enforced by the write itself: a live or
    /// finished app cannot be dragged back to `importing` (which used to
    /// clobber a running app's badge on Retry), and an import may only be
    /// re-marked from a state Retry is for.
    #[tokio::test]
    async fn illegal_app_status_moves_are_refused_not_written() {
        let pool = connect("sqlite::memory:").await.expect("memory db");
        insert_app(&pool, "a", "a", "a.localhost").await;
        assert_eq!(
            get_app(&pool, "a").await.expect("get").expect("row").status,
            AppStatus::Pending,
            "the schema default decodes as Pending"
        );

        // A finished deploy leaves the app running.
        write_app_status(
            &pool,
            "a",
            AppStatus::Running,
            None,
            None,
            WriteGuard::Table,
        )
        .await
        .expect("running");
        let refused = write_app_status(
            &pool,
            "a",
            AppStatus::Importing,
            None,
            None,
            WriteGuard::Table,
        )
        .await
        .expect("refused");
        assert_eq!(
            refused,
            StatusWrite::Refused {
                current: AppStatus::Running
            },
            "a running app never becomes importing"
        );
        assert_eq!(
            get_app(&pool, "a").await.expect("get").expect("row").status,
            AppStatus::Running
        );

        // A failed import may be retried, and only an importing row reports
        // the import's own outcome.
        write_app_status(&pool, "a", AppStatus::Failed, None, None, WriteGuard::Table)
            .await
            .expect("failed");
        write_app_status(
            &pool,
            "a",
            AppStatus::Importing,
            None,
            None,
            WriteGuard::Table,
        )
        .await
        .expect("retry legal from failed");
        let landed = finish_app_import(&pool, "a", AppStatus::Error, Some("boom"))
            .await
            .expect("import outcome");
        assert!(landed.is_applied());
        let stale = finish_app_import(&pool, "a", AppStatus::Provisioned, None)
            .await
            .expect("second outcome");
        assert!(!stale.is_applied(), "an import reports its outcome once");
    }

    /// A verification that loses the race reports `RivalWon` (the service
    /// answers 409), never a 500: the flip hits the partial unique index when
    /// a rival won, and the violation is the loser's signal.
    #[tokio::test]
    async fn verify_maps_a_lost_race_to_rival_won() {
        let pool = connect("sqlite::memory:").await.expect("memory db");
        insert_app(&pool, "a", "a", "a.localhost").await;
        insert_app(&pool, "b", "b", "b.localhost").await;
        add_domain(
            &pool,
            "a",
            "race.test",
            DomainStatus::Verified,
            "tok",
            Some("now"),
        )
        .await
        .expect("rival");
        add_domain(&pool, "b", "race.test", DomainStatus::Pending, "tok", None)
            .await
            .expect("own pending");
        assert_eq!(
            verify_domain(&pool, "b", "race.test")
                .await
                .expect("a lost race is not a 500"),
            VerifyOutcome::RivalWon,
            "the loser is told a rival won"
        );
        assert_eq!(
            verified_domain_owner(&pool, "race.test")
                .await
                .expect("owner")
                .as_deref(),
            Some("a"),
            "the rival still holds the name"
        );
    }

    /// `rival_won` classifies by sqlx's error kind, never the message: a
    /// real partial-index refusal counts, any other failure does not.
    #[tokio::test]
    async fn rival_won_detects_unique_violations_structurally() {
        let pool = connect("sqlite::memory:").await.expect("memory db");
        insert_app(&pool, "a", "a", "a.localhost").await;
        insert_app(&pool, "b", "b", "b.localhost").await;
        add_domain(
            &pool,
            "a",
            "race.test",
            DomainStatus::Verified,
            "tok",
            Some("now"),
        )
        .await
        .expect("rival");
        add_domain(&pool, "b", "race.test", DomainStatus::Pending, "tok", None)
            .await
            .expect("own pending");
        let refused = sqlx::query("UPDATE app_domain SET status = 'verified' WHERE app_id = 'b'")
            .execute(&pool)
            .await
            .expect_err("the partial index refuses the second verified row");
        assert!(
            rival_won(&refused),
            "a unique violation is a rival win: {refused}"
        );
        let missing = sqlx::query("UPDATE no_such_table SET x = 1")
            .execute(&pool)
            .await
            .expect_err("missing table");
        assert!(!rival_won(&missing), "other failures are not rival wins");
    }

    /// A name-only write must not carry a stale slug/prefix back: a concurrent
    /// slug rename that commits after the caller read the row has to survive.
    #[tokio::test]
    async fn a_name_only_update_leaves_the_slug_and_prefix_alone() {
        let pool = connect("sqlite::memory:").await.expect("memory db");
        insert_app(&pool, "a1", "old", "old.localhost").await;
        // Another rename commits after the caller read the row.
        rename_app(
            &pool,
            "a1",
            "old",
            "new",
            "new.localhost",
            "git/new/",
            "s3://noite/fleets/new",
        )
        .await
        .expect("slug rename");
        rename_app_name(&pool, "a1", "Renamed")
            .await
            .expect("name write");
        let app = get_app(&pool, "a1").await.expect("read").expect("row");
        assert_eq!(app.name, "Renamed");
        assert_eq!(app.slug, "new", "a name write must not revert the slug");
        assert_eq!(app.subdomain, "new.localhost");
        assert_eq!(app.git_prefix, "git/new/");
        assert_eq!(app.fleet_bucket, "s3://noite/fleets/new");
    }

    /// The mirror image: a slug move that was not asked to rename the app must
    /// not write the name, or a name-only rename that committed after the move
    /// read the row would be undone by the move's row write (review finding,
    /// 2026-11-12).
    #[tokio::test]
    async fn a_slug_only_write_leaves_a_newer_name_alone() {
        let pool = connect("sqlite::memory:").await.expect("memory db");
        insert_app(&pool, "a1", "old", "old.localhost").await;
        // The name write commits while the slug move is under way.
        rename_app_name(&pool, "a1", "Renamed")
            .await
            .expect("name write");
        rename_app_slug(
            &pool,
            "a1",
            "new",
            "new.localhost",
            "git/new/",
            "s3://noite/fleets/new",
        )
        .await
        .expect("slug write");
        let app = get_app(&pool, "a1").await.expect("read").expect("row");
        assert_eq!(app.name, "Renamed", "a slug write must not revert the name");
        assert_eq!(app.slug, "new");
        assert_eq!(app.subdomain, "new.localhost");
        assert_eq!(app.git_prefix, "git/new/");
        assert_eq!(app.fleet_bucket, "s3://noite/fleets/new");
    }

    /// A delete never runs alone: the previous delete's background wipe
    /// (`clear_app_purges`), the credential sweep and the reconcile loop all
    /// commit on the same database while it runs. `delete_app` reads the slug
    /// before it writes, so a deferred begin would let one of those commits
    /// land between the read and the `DELETE` — `SQLITE_BUSY_SNAPSHOT`,
    /// reported as `database is locked` and never retried by the busy
    /// timeout — and the app would stay undeleted with an internal error. The
    /// transaction takes the write lock up front (`BEGIN IMMEDIATE`), so the
    /// concurrent writer waits instead. This failed with the deferred begin.
    #[tokio::test]
    async fn a_concurrent_writer_never_fails_the_delete() {
        let dir = std::env::temp_dir().join(format!("noite-delete-app-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        let pool = connect(&url).await.expect("connect");

        // Stands in for the wipe's tombstone clear: a writer that commits
        // between this transaction's read and its write.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = tokio::spawn({
            let pool = pool.clone();
            let stop = stop.clone();
            async move {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    sqlx::query(
                        "INSERT OR REPLACE INTO main.app_purge (app_id, slug, created_at) \
                         VALUES ('noise', 'noise', datetime('now'))",
                    )
                    .execute(&pool)
                    .await
                    .expect("concurrent writer");
                    // No wall-clock throttle: the loop's own commit is the
                    // pace, and yielding keeps the delete's task scheduled.
                    tokio::task::yield_now().await;
                }
            }
        });

        let mut failed = Vec::new();
        for i in 0..40 {
            let id = format!("app-{i}");
            let slug = format!("slug-{i}");
            insert_app(&pool, &id, &slug, &format!("{slug}.localhost")).await;
            if let Err(e) = delete_app(&pool, &id).await {
                failed.push(format!("{id}: {e}"));
            } else {
                assert!(
                    get_app(&pool, &id).await.expect("lookup").is_none(),
                    "{id} was deleted"
                );
                let tombstone: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM main.app_purge WHERE app_id = ?")
                        .bind(&id)
                        .fetch_one(&pool)
                        .await
                        .expect("tombstone");
                assert_eq!(tombstone, 1, "{id} keeps its purge tombstone");
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.await.expect("writer task");
        assert!(
            failed.is_empty(),
            "a concurrent writer failed the delete: {failed:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A transfer import claim keys on the destination project with no FK;
    /// deleting the project must clear it, or the claim orphans forever and a
    /// stale `running` row can outlive its project.
    #[tokio::test]
    async fn delete_app_purges_transfer_import_claims() {
        let pool = connect("sqlite::memory:").await.expect("memory db");
        insert_app(&pool, "imported", "imported", "imported.localhost").await;
        sqlx::query(
            "INSERT INTO main.transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES ('imported', 'move-1', 'test', 'hash', 'running', NULL, '2026-01-01T00:00:00.000Z', NULL)",
        )
        .execute(&pool)
        .await
        .expect("claim");
        sqlx::query(
            "INSERT INTO main.transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES ('imported', 'move-2', 'test', 'hash2', 'failed', NULL, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:01.000Z')",
        )
        .execute(&pool)
        .await
        .expect("failed claim");

        delete_app(&pool, "imported").await.expect("delete");
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM main.transfer_import WHERE project_id = ?")
                .bind("imported")
                .fetch_one(&pool)
                .await
                .expect("count");
        assert_eq!(rows, 0, "every claim for the deleted project is gone");
    }
}
