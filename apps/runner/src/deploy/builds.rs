//! Non-serving build checks (stack spec §4.6): build a named draft ref
//! exactly as a deploy would, without deploying anything.
//!
//! A build check exists so a caller (Outer's `check`) can prove a staged
//! tree compiles before shipping it. It must never be a back door into the
//! deploy machine: no target, no environment, no fleet or host, no
//! desired/serving SHA, no release command, no D1 migration, no publish or
//! content gate, no activation. This module therefore reads the *same* build
//! stage a deploy reads (`deploy::run_build_stage`: tenant env, per-app uid
//! drop, capped build cgroup, persistent build cache, install/`build`/Noite
//! CI/`cf` conversion, build-output and deploy-root validation) and stops
//! the moment a deploy root exists.
//!
//! **The source is pinned at admission, never re-resolved here.** A draft
//! ref is mutable (`prune_old_bundles` drops a superseded tip bundle, a
//! draft delete removes the mirror ref), so a queued build that re-resolved
//! the ref could build newer bytes or nothing at all. `pin_input` copies the
//! exact commit's bundle into a runner-owned, per-build object
//! (`build-checks/<slug>/<build-id>.bundle`) while holding the app's WAL
//! lock — the same lock pushes, server-side ref moves, rename and delete
//! take — and the worker fetches only that object. A missing input fails
//! closed (`stale`); it never falls back to the live ref. The object is
//! removed when the row turns terminal (and by the boot sweep if a crash
//! beat that).
//!
//! Bounds: the log keeps a 64 KiB UTF-8 tail (`log_truncated` records the
//! drop), a run is cut at [`build_lifetime`], a queued row is failed after
//! [`QUEUE_MAX_SECS`], at most [`MAX_ACTIVE_PER_PROJECT`] builds may be
//! queued/running per project, and a runner restart marks every `running`
//! row `stale` while queued rows resume from their pinned input. Terminal
//! rows are receipts with a documented [`RECEIPT_TTL_SECS`] read horizon.
//!
//! Quiescence: the worker writes no shared refs and no serving state, so a
//! rename/move fence need not drain a running check; admission takes the
//! WAL lock (so a delete or rename cannot interleave the pin) and
//! `db::delete_app` removes this project's rows, so a delete always wins.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;

use crate::config::Config;
use crate::deploy::{self, BuildLog, DeployTarget};
use crate::models::{new_id, now_iso, App};
use crate::{
    deploy::source,
    git::git_http,
    host::{exec, s3},
};

/// `project_build.status` vocabulary. `stale` is terminal and means the run
/// was interrupted (restart, lifetime cut) or its pinned input is gone: the
/// outcome is unknown, never a substituted build.
pub const SUCCESS: &str = "success";
pub const FAILED: &str = "failed";
pub const STALE: &str = "stale";

/// Terminal statuses: the receipt set `GET /api/v1/usage` reads as `build_ms`.
pub const TERMINAL: &[&str] = &[SUCCESS, FAILED, STALE];

/// Documented read horizon of a terminal build receipt. Past it the row is
/// still kept (metering), but the typed API answers 410
/// `build_receipt_expired`.
pub const RECEIPT_TTL_SECS: i64 = 24 * 60 * 60;

/// A queued build that waited longer than this is failed: its queue slot is
/// not a promise to build eventually.
pub const QUEUE_MAX_SECS: i64 = 30 * 60;

/// At most this many `queued` + `running` builds per project. Admission past
/// it answers 503 `build_queue_full` (retry later).
pub const MAX_ACTIVE_PER_PROJECT: i64 = 4;

/// Bounded log: the tail kept in `project_build.log`.
pub const LOG_CAP_BYTES: usize = 64 * 1024;
/// Output kept per successful step (deploy parity).
const STEP_OUTPUT_TAIL: usize = 4 * 1024;
/// Marker file inside a build worktree: only directories carrying it are
/// removed by the boot sweep, so a deploy worktree is never touched.
const WORK_MARKER: &str = ".noite-build-check";
/// Prefix of the immutable per-build input bundle (runner-owned).
pub const INPUT_PREFIX: &str = "build-checks";

/// One build row as stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BuildRow {
    pub id: String,
    pub project_id: String,
    pub source_ref: String,
    pub sha: String,
    pub input_key: String,
    pub status: String,
    pub error: Option<String>,
    pub log: String,
    pub log_truncated: i64,
    /// Number of lines dropped from the head of the bounded tail; Void log
    /// cursors offset their 1-based seq numbering by this so follow readers
    /// keep stable seqs across log-cap wraps.
    pub log_seq_base: i64,
    pub created_at: String,
    pub updated_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

impl BuildRow {
    pub fn is_terminal(&self) -> bool {
        TERMINAL.contains(&self.status.as_str())
    }

    /// `finished_at + RECEIPT_TTL_SECS` (RFC-3339), for terminal rows only.
    pub fn receipt_expires_at(&self) -> Option<String> {
        let finished = self.finished_at.as_deref()?;
        let parsed = chrono::DateTime::parse_from_rfc3339(finished).ok()?;
        Some(
            (parsed.with_timezone(&chrono::Utc) + chrono::Duration::seconds(RECEIPT_TTL_SECS))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
    }

    /// Whether the receipt's documented read horizon has passed.
    pub fn receipt_expired(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        let Some(expires) = self.receipt_expires_at() else {
            return false;
        };
        chrono::DateTime::parse_from_rfc3339(&expires)
            .map(|at| now >= at.with_timezone(&chrono::Utc))
            .unwrap_or(false)
    }
}

/// The immutable input object key for one build.
pub fn input_key(slug: &str, build_id: &str) -> String {
    format!("{INPUT_PREFIX}/{slug}/{build_id}.bundle")
}

/// The maximum wall time one check may run: three per-step budgets (install,
/// build, CI) plus a drain grace. Steps themselves are already bounded by
/// `cfg.build_timeout_s`.
pub fn build_lifetime(cfg: &Config) -> Duration {
    Duration::from_secs(cfg.build_timeout_s.saturating_mul(3).saturating_add(120))
}

/// One row by `(project, id)`: the API's project-confined read.
pub async fn get(pool: &SqlitePool, project_id: &str, id: &str) -> sqlx::Result<Option<BuildRow>> {
    sqlx::query_as("SELECT * FROM project_build WHERE id = ? AND project_id = ?")
        .bind(id)
        .bind(project_id)
        .fetch_optional(pool)
        .await
}

/// `queued` + `running` rows of one project (admission cap).
pub async fn active_count(pool: &SqlitePool, project_id: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM project_build WHERE project_id = ? AND status IN ('queued','running')",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await
}

/// Keep the bounded UTF-8 tail of `log + text`, counting every newline that
/// falls off the head so the persisted seq base advances by exactly the
/// number of complete lines dropped.
fn bounded_log(log: &str, seq_base: i64, text: &str) -> (String, i64, bool) {
    let combined = format!("{log}{text}");
    if combined.len() <= LOG_CAP_BYTES {
        return (combined, seq_base, false);
    }
    let mut tail = crate::deploy::lifecycle::tail_utf8(&combined, LOG_CAP_BYTES);
    let mut dropped_bytes = combined.len() - tail.len();
    if let Some(rest) = tail.strip_prefix('\n') {
        // The cut landed on a line terminator: keep the line boundary with
        // the dropped prefix instead of surfacing an empty leading line.
        tail = rest;
        dropped_bytes += 1;
    }
    let dropped_lines = combined.as_bytes()[..dropped_bytes]
        .iter()
        .filter(|&&b| b == b'\n')
        .count() as i64;
    (
        tail.to_string(),
        seq_base.saturating_add(dropped_lines),
        true,
    )
}

/// Append one log line to a running row, keeping the bounded tail. `false`
/// when the row is no longer running (another writer closed it) — the run
/// must stop rather than keep working for a receipt that already closed.
pub async fn append_log(pool: &SqlitePool, id: &str, text: &str) -> sqlx::Result<bool> {
    let Some((log, truncated, seq_base)): Option<(String, i64, i64)> =
        sqlx::query_as("SELECT log, log_truncated, log_seq_base FROM project_build WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(false);
    };
    let (tail, seq_base, over) = bounded_log(&log, seq_base, text);
    let done = sqlx::query(
        "UPDATE project_build SET log = ?, log_truncated = ?, log_seq_base = ?, updated_at = ? \
         WHERE id = ? AND status = 'running'",
    )
    .bind(&tail)
    .bind(if over { 1 } else { truncated })
    .bind(seq_base)
    .bind(now_iso())
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Close a `queued`/`running` row with a terminal status, appending the final
/// log text. Returns whether this call closed it (a concurrent sweep wins
/// exactly once). `input_key` is cleared by the caller after the object is
/// deleted.
pub async fn close(
    pool: &SqlitePool,
    id: &str,
    status: &str,
    error: Option<&str>,
    text: &str,
) -> sqlx::Result<bool> {
    let Some((log, truncated, seq_base)): Option<(String, i64, i64)> =
        sqlx::query_as("SELECT log, log_truncated, log_seq_base FROM project_build WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(false);
    };
    let (tail, seq_base, over) = bounded_log(&log, seq_base, text);
    let now = now_iso();
    let done = sqlx::query(
        "UPDATE project_build SET status = ?, error = ?, log = ?, log_truncated = ?, \
         log_seq_base = ?, finished_at = ?, updated_at = ? \
         WHERE id = ? AND status IN ('queued','running')",
    )
    .bind(status)
    .bind(error)
    .bind(&tail)
    .bind(if over { 1 } else { truncated })
    .bind(seq_base)
    .bind(&now)
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Persist the measured tenant builder stage on one build row. The update
/// never touches status/logs and only applies while the row is still
/// `running`: a sweep or restart that already closed it keeps NULL (unknown)
/// instead of attaching a measurement to an abandoned attempt.
pub(crate) async fn set_build_stage_ms(pool: &SqlitePool, id: &str, ms: i64) -> sqlx::Result<()> {
    sqlx::query("UPDATE project_build SET build_stage_ms = ? WHERE id = ? AND status = 'running'")
        .bind(ms)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The oldest queued rows this tick may consider (a busy app's row must not
/// starve another project's build).
async fn queued_ids(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT id FROM project_build WHERE status = 'queued' ORDER BY created_at ASC LIMIT 32",
    )
    .fetch_all(pool)
    .await
}

/// Claim one exact queued row (queued → running).
async fn claim_id(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<BuildRow>> {
    let now = now_iso();
    sqlx::query_as(
        "UPDATE project_build SET status = 'running', started_at = ?, updated_at = ? \
         WHERE id = ? AND status = 'queued' RETURNING *",
    )
    .bind(&now)
    .bind(&now)
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// Mark every `running` row `stale`: at boot no build of this process is
/// alive, so any such row died with its runner. Its pinned input stays until
/// the sweep removes it.
pub async fn recover_running(pool: &SqlitePool) {
    let now = now_iso();
    if let Err(e) = sqlx::query(
        "UPDATE project_build SET status = 'stale', \
         error = 'build interrupted by a runner restart; start a new build', \
         finished_at = ?, updated_at = ?, \
         log = log || 'ERROR: build interrupted by a runner restart; start a new build\n' \
         WHERE status = 'running'",
    )
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "build worker: restart recovery failed");
    }
}

/// Periodic housekeeping: lifetime/queue bounds, stale worktrees and terminal
/// input cleanup. Never fails a row another writer already closed.
pub async fn sweep(pool: &SqlitePool, cfg: &Config) {
    let now = chrono::Utc::now();
    let lifetime = build_lifetime(cfg).as_secs() as i64;
    // A running row past its own cut is dead (its task would have timed out
    // already): close it stale with one grace minute.
    let running_cut = (now - chrono::Duration::seconds(lifetime + 60))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    if let Err(e) = sqlx::query(
        "UPDATE project_build SET status = 'stale', \
         error = 'build exceeded its lifetime; start a new build', \
         finished_at = ?, updated_at = ?, \
         log = log || 'ERROR: build exceeded its lifetime; start a new build\n' \
         WHERE status = 'running' AND started_at IS NOT NULL AND started_at < ?",
    )
    .bind(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    .bind(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    .bind(&running_cut)
    .execute(pool)
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "build worker: lifetime sweep failed");
    }
    // A queued row past the queue bound is failed: a retryable check that
    // never got a slot must surface, not wait forever.
    let queued_cut = (now - chrono::Duration::seconds(QUEUE_MAX_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    if let Err(e) = sqlx::query(
        "UPDATE project_build SET status = 'failed', error = ?, finished_at = ?, updated_at = ?, \
         log = log || 'ERROR: build timed out in the queue; start a new build\n' \
         WHERE status = 'queued' AND created_at < ?",
    )
    .bind(format!(
        "build timed out in the queue after {} min; start a new build",
        QUEUE_MAX_SECS / 60
    ))
    .bind(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    .bind(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    .bind(&queued_cut)
    .execute(pool)
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), "build worker: queue sweep failed");
    }
    cleanup_terminal_inputs(pool, cfg).await;
    gc_orphan_pins(pool, cfg).await;
    cleanup_worktrees(
        cfg,
        Duration::from_secs(u64::try_from(lifetime + 60).unwrap_or(u64::MAX)),
    )
    .await;
}

/// Delete the pinned input object of terminal rows (finished a minute ago or
/// more, so the worker's own delete is never raced) and clear its key. A
/// failed delete keeps the key for the next sweep.
async fn cleanup_terminal_inputs(pool: &SqlitePool, cfg: &Config) {
    let cut = (chrono::Utc::now() - chrono::Duration::seconds(60))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rows: Vec<(String, String)> = match sqlx::query_as(
        "SELECT id, input_key FROM project_build \
         WHERE status IN ('success','failed','stale') AND input_key != '' \
         AND finished_at IS NOT NULL AND finished_at < ? LIMIT 20",
    )
    .bind(&cut)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "build worker: input cleanup read failed");
            return;
        }
    };
    for (id, key) in rows {
        match s3::s3_delete_key(cfg, &key).await {
            Ok(()) => {
                let _ = sqlx::query("UPDATE project_build SET input_key = '' WHERE id = ?")
                    .bind(&id)
                    .execute(pool)
                    .await;
            }
            Err(e) => {
                tracing::warn!(build_id = %id, error = %format!("{e:#}"), "build worker: input delete failed; retrying next sweep")
            }
        }
    }
}

/// Orphan-pin GC cadence: a full list of the pin namespace is cheap enough
/// every 15 minutes, never on the 2 s worker tick (a store slowdown must not
/// delay builds).
const GC_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Pins examined per GC pass; the cursor rotates over the candidate list so
/// every orphan is eventually considered even past this window.
const GC_WINDOW: usize = 200;
static GC_LAST_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static GC_CURSOR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn millis_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Throttled entry point called from every sweep.
pub(crate) async fn gc_orphan_pins(pool: &SqlitePool, cfg: &Config) {
    let now = millis_now();
    let last = GC_LAST_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) < u64::try_from(GC_INTERVAL.as_millis()).unwrap_or(u64::MAX) {
        return;
    }
    GC_LAST_MS.store(now, std::sync::atomic::Ordering::Relaxed);
    let cutoff = chrono::Utc::now() - chrono::Duration::hours(1);
    if let Err(e) = gc_orphan_pins_pass(pool, cfg, cutoff).await {
        tracing::warn!(error = %format!("{e:#}"), "build worker: orphan pin GC failed");
    }
}

/// One GC pass: list the pin namespace, rotate a window over the candidates
/// older than `cutoff`, batch-check their rows, and delete unreferenced
/// objects. Pins younger than the cutoff may belong to an admission still
/// committing.
pub(crate) async fn gc_orphan_pins_pass(
    pool: &SqlitePool,
    cfg: &Config,
    cutoff: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<()> {
    let listing = s3::s3_list_prefix(cfg, &cfg.s3_bucket, &format!("{INPUT_PREFIX}/")).await?;
    let value: serde_json::Value = serde_json::from_str(&listing)?;
    let Some(contents) = value.get("Contents").and_then(|c| c.as_array()) else {
        return Ok(());
    };
    let candidates = orphan_pin_candidates(contents, cutoff);
    if candidates.is_empty() {
        return Ok(());
    }
    let start =
        GC_CURSOR.fetch_add(GC_WINDOW, std::sync::atomic::Ordering::Relaxed) % candidates.len();
    let window: Vec<(String, String)> = rotated_indices(candidates.len(), start, GC_WINDOW)
        .into_iter()
        .map(|index| candidates[index].clone())
        .collect();
    let mut known: HashSet<String> = HashSet::new();
    for chunk in window.chunks(200) {
        let mut sql = String::from("SELECT id FROM project_build WHERE id IN (");
        sql.push_str(&vec!["?"; chunk.len()].join(","));
        sql.push(')');
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
        for (_, id) in chunk {
            query = query.bind(id);
        }
        for id in query.fetch_all(pool).await? {
            known.insert(id);
        }
    }
    for (key, id) in &window {
        if !known.contains(id) {
            let _ = s3::s3_delete_key(cfg, key).await;
        }
    }
    Ok(())
}

/// Pins older than `cutoff`, as `(key, build id)`. A key without the
/// `<id>.bundle` shape or a parseable `LastModified` is left alone.
pub(crate) fn orphan_pin_candidates(
    contents: &[serde_json::Value],
    cutoff: chrono::DateTime<chrono::Utc>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for object in contents {
        let Some(key) = object.get("Key").and_then(|k| k.as_str()) else {
            continue;
        };
        let Some(modified) = object
            .get("LastModified")
            .and_then(|v| v.as_str())
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
        else {
            continue;
        };
        if modified.with_timezone(&chrono::Utc) >= cutoff {
            continue;
        }
        let Some(id) = key
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".bundle"))
        else {
            continue;
        };
        out.push((key.to_string(), id.to_string()));
    }
    out
}

/// `take` indices starting at `start`, wrapping: the GC window rotates over
/// the whole candidate list across passes.
pub(crate) fn rotated_indices(len: usize, start: usize, take: usize) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    (0..take.min(len))
        .map(|offset| (start + offset) % len)
        .collect()
}

/// Rename support: queued builds under the old slug can never be fetched
/// again, so they close `stale`; every remaining key (running and terminal)
/// is rewritten to the moved prefix under the same guards the rename holds.
pub async fn on_slug_moved(
    pool: &SqlitePool,
    project_id: &str,
    old_prefix: &str,
    new_prefix: &str,
) -> sqlx::Result<()> {
    let now = now_iso();
    let stale = format!(
        "project renamed; start the build again ({} -> {})",
        old_prefix, new_prefix
    );
    sqlx::query(
        "UPDATE project_build SET status = 'stale', error = ?, finished_at = ?, updated_at = ?, \
         log = log || ? WHERE project_id = ? AND status = 'queued'",
    )
    .bind(&stale)
    .bind(&now)
    .bind(&now)
    .bind(format!("ERROR: {stale}\n"))
    .bind(project_id)
    .execute(pool)
    .await?;
    let like = format!("{old_prefix}%");
    sqlx::query(
        "UPDATE project_build SET input_key = ? || substr(input_key, ?) \
         WHERE project_id = ? AND input_key LIKE ?",
    )
    .bind(new_prefix)
    .bind(i64::try_from(old_prefix.len() + 1).unwrap_or(i64::MAX))
    .bind(project_id)
    .bind(&like)
    .execute(pool)
    .await?;
    Ok(())
}

/// Remove marked, abandoned build worktrees (a crash leaves them behind).
/// Only directories carrying [`WORK_MARKER`] are touched, so deploy worktrees
/// under the same tree are never candidates.
async fn cleanup_worktrees(cfg: &Config, older_than: Duration) {
    let root = exec::work_root(cfg).join("builds");
    let Ok(mut slugs) = tokio::fs::read_dir(&root).await else {
        return;
    };
    while let Ok(Some(slug)) = slugs.next_entry().await {
        let Ok(mut runs) = tokio::fs::read_dir(slug.path()).await else {
            continue;
        };
        while let Ok(Some(run)) = runs.next_entry().await {
            let path = run.path();
            if tokio::fs::try_exists(path.join(WORK_MARKER))
                .await
                .unwrap_or(false)
            {
                let stale = run
                    .metadata()
                    .await
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|at| at.elapsed().ok())
                    .is_some_and(|age| age >= older_than);
                if stale {
                    let _ = tokio::fs::remove_dir_all(&path).await;
                }
            }
        }
    }
}

/// Worker entry point: recover, then tick until shutdown.
pub async fn run_worker_forever(
    pool: SqlitePool,
    cfg: Arc<Config>,
    deploying: deploy::Deploying,
    shutdown: Arc<AtomicBool>,
) {
    recover_running(&pool).await;
    while !shutdown.load(Ordering::Relaxed) {
        // One supervised tick per iteration: a panic inside tenant-influenced
        // parsing kills only that tick (and releases its claim/row to the
        // sweep), never the worker or the queue behind it.
        match tokio::spawn(tick(pool.clone(), cfg.clone(), deploying.clone())).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %format!("{e:#}"), "build worker tick failed"),
            Err(e) if e.is_panic() => {
                tracing::error!(error = %e, "build worker tick panicked; continuing")
            }
            Err(e) => tracing::warn!(error = %e, "build worker tick was cancelled"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// One tick: sweep, then drive at most one queued build (the heavy gate
/// serializes builds anyway; claiming one keeps the loop honest).
pub(crate) async fn tick(
    pool: SqlitePool,
    cfg: Arc<Config>,
    deploying: deploy::Deploying,
) -> anyhow::Result<()> {
    let (pool, cfg, deploying) = (&pool, &*cfg, &deploying);
    sweep(pool, cfg).await;
    drive_one(pool, cfg, deploying, deploy::shared_heavy_gate(cfg)).await
}

/// Claim and run at most one queued build under `gate`. Split from [`tick`]
/// so the gate-before-claim ordering is testable without the process-global
/// pool or the sweep's timing.
pub(crate) async fn drive_one(
    pool: &SqlitePool,
    cfg: &Config,
    deploying: &deploy::Deploying,
    gate: &deploy::HeavyGate,
) -> anyhow::Result<()> {
    for id in queued_ids(pool).await? {
        let Some(row): Option<BuildRow> =
            sqlx::query_as("SELECT * FROM project_build WHERE id = ? AND status = 'queued'")
                .bind(&id)
                .fetch_optional(pool)
                .await?
        else {
            continue;
        };
        let Some(app) = crate::db::get_app(pool, &row.project_id).await? else {
            // The project was deleted between admission and this claim:
            // nothing may build for it, and the row is a receipt of that.
            close(
                pool,
                &row.id,
                STALE,
                Some("project deleted before the build started"),
                "ERROR: project deleted before the build started\n",
            )
            .await?;
            continue;
        };
        // The global heavy-job pool (stack spec §9.2) bounds *every* build in
        // this process: take a permit before claiming the app/row, so a check
        // can never run beside a deploy, CI run or Replay. Non-serving checks
        // yield to production deploys (preview priority).
        let _slot = gate.acquire(deploy::HeavyPriority::Preview).await;
        // One build per app at a time: builds share the app's cache and uid
        // with deploys, so a busy app is skipped (its row stays queued) in
        // favour of another project instead of racing a deploy.
        let Some(_claim) = deploy::claim_owned(deploying, &app.id).await else {
            continue;
        };
        let Some(claimed) = claim_id(pool, &row.id).await? else {
            continue;
        };
        run_one(pool, cfg, app, claimed).await;
        return Ok(());
    }
    Ok(())
}

/// The worktree guard: creates the work dir with the marker and always
/// removes it.
struct Worktree {
    path: PathBuf,
}

impl Worktree {
    async fn create(cfg: &Config, slug: &str) -> anyhow::Result<Self> {
        let root = exec::work_root(cfg);
        let path = root.join("builds").join(slug).join(format!(
            "{}-build-check",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        ));
        tokio::fs::create_dir_all(&path).await?;
        tokio::fs::write(path.join(WORK_MARKER), b"build-check\n").await?;
        // The build uid must be able to traverse into its worktree (bun lists
        // parent directories); mirror the deploy layout.
        #[cfg(unix)]
        if let Some(slug_dir) = path.parent() {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(slug_dir, std::fs::Permissions::from_mode(0o755));
        }
        Ok(Self { path })
    }
}

/// Run one claimed build to a terminal receipt.
async fn run_one(pool: &SqlitePool, cfg: &Config, app: App, row: BuildRow) {
    let work = match Worktree::create(cfg, &app.slug).await {
        Ok(work) => work,
        Err(e) => {
            let reason = format!("could not prepare the build worktree: {e:#}");
            let _ = close(
                pool,
                &row.id,
                FAILED,
                Some(&reason),
                &format!("ERROR: {reason}\n"),
            )
            .await;
            return;
        }
    };
    let lifetime = build_lifetime(cfg);
    // The pin is the only source: a missing/unreadable one is an unknown
    // outcome (`stale`), never a build failure of a valid tree.
    let fetched = match fetch_pinned(pool, cfg, &row, &work.path).await {
        Ok(src) => src,
        Err(e) => {
            let detail = crate::deploy::lifecycle::strip_ansi(&format!("{e:#}")).into_owned();
            let summary = crate::deploy::lifecycle::tail_utf8(detail.trim_end(), 1024)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("pinned build input unavailable")
                .to_string();
            let _ = close(
                pool,
                &row.id,
                STALE,
                Some(&summary),
                &format!("ERROR: {summary}\n"),
            )
            .await;
            cleanup_after_run(pool, cfg, &app, &row, &work.path).await;
            return;
        }
    };
    let build = tokio::time::timeout(
        lifetime,
        run_build(pool, cfg, &app, &row, &work.path, fetched),
    )
    .await;
    match build {
        Ok(Ok(())) => {
            let text = "✓ build ok: the tree produces a deployable root\n";
            let _ = close(pool, &row.id, SUCCESS, None, text).await;
        }
        Ok(Err(e)) => {
            let detail = crate::deploy::lifecycle::strip_ansi(&format!("{e:#}")).into_owned();
            let detail =
                crate::deploy::lifecycle::tail_utf8(detail.trim_end(), 24 * 1024).to_string();
            let summary = detail
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("build failed")
                .trim()
                .to_string();
            let _ = close(
                pool,
                &row.id,
                FAILED,
                Some(&summary),
                &format!("ERROR: {summary}\n{detail}\n"),
            )
            .await;
        }
        Err(_) => {
            let reason = format!("build exceeded its {}s lifetime", lifetime.as_secs());
            let _ = close(
                pool,
                &row.id,
                STALE,
                Some(&reason),
                &format!("ERROR: {reason}\n"),
            )
            .await;
        }
    }
    cleanup_after_run(pool, cfg, &app, &row, &work.path).await;
}

/// Worktree/cache cleanup plus the input delete the sweep would otherwise
/// retry. Deleting an already-moved (renamed) key is a no-op for the next
/// sweep because the row's key was rewritten with the prefix.
async fn cleanup_after_run(
    pool: &SqlitePool,
    cfg: &Config,
    app: &App,
    row: &BuildRow,
    work: &Path,
) {
    let _ = tokio::fs::remove_dir_all(work).await;
    exec::prune_build_cache(&exec::build_cache_dir(cfg, &app.slug), cfg.build_cache_mb);
    let key: Option<String> =
        sqlx::query_scalar("SELECT input_key FROM project_build WHERE id = ?")
            .bind(&row.id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    let Some(key) = key.filter(|k| !k.is_empty()) else {
        return;
    };
    if let Err(e) = s3::s3_delete_key(cfg, &key).await {
        tracing::warn!(build_id = %row.id, error = %format!("{e:#}"), "build worker: input delete failed; sweep retries");
    } else {
        let _ = sqlx::query("UPDATE project_build SET input_key = '' WHERE id = ?")
            .bind(&row.id)
            .execute(pool)
            .await;
    }
}

/// Fetch the pinned input and run the deploy build stage on it. Returns the
/// stage outputs (for tests) and the checked-out source dir.
async fn run_build(
    pool: &SqlitePool,
    cfg: &Config,
    app: &App,
    row: &BuildRow,
    work: &Path,
    src: PathBuf,
) -> anyhow::Result<()> {
    let mut log = RowLog {
        pool,
        id: row.id.clone(),
    };
    log.step(
        "source",
        &format!(
            "{} pinned at {} ({})",
            row.source_ref,
            &row.sha[..12.min(row.sha.len())],
            row.input_key
        ),
    )
    .await?;
    let mut stage_ms = None;
    let staged_res = deploy::run_build_stage(
        pool,
        cfg,
        app,
        &DeployTarget::Production,
        work,
        &src,
        &mut log,
        &mut stage_ms,
    )
    .await;
    // Record the measured builder stage on the running row before the worker
    // closes it. Guarded to an in-flight row: a sweep that already closed it
    // (or a restart) leaves NULL (unknown) instead of 0.
    if let Some(ms) = stage_ms {
        if let Err(e) = set_build_stage_ms(pool, &row.id, ms).await {
            tracing::warn!(
                build_id = %row.id,
                error = %format!("{e:#}"),
                "build check: stage measurement not persisted"
            );
        }
    }
    let staged = staged_res?;
    // Deploy-root parity: the exact containment rule the deploy applies
    // after taking the tree back (canonical root inside the worktree, no
    // symlinked config), so a tree the check calls ok is one the deploy would
    // also accept.
    let src_root = src.canonicalize()?;
    let root = deploy::contained_deploy_root(&src_root, &staged.deploy_root)?;
    log.log(&format!("✓ build: {}\n", root.display())).await?;
    Ok(())
}

/// Download the per-build input bundle and check out exactly its pinned sha.
/// There is deliberately no fallback to a live ref or mirror: the input is
/// the pin, and a missing/undecodable one fails the build instead of
/// building different bytes.
pub(crate) async fn fetch_pinned(
    pool: &SqlitePool,
    cfg: &Config,
    row: &BuildRow,
    work: &Path,
) -> anyhow::Result<PathBuf> {
    // Rename rewrites the row's key after moving the prefix; a worker that
    // loaded the row before that retries with the committed key rather than
    // failing a still-valid pin.
    let mut key = row.input_key.clone();
    let mut result = fetch_bundle(cfg, work, &key, &row.sha).await;
    if result.is_err() {
        if let Some(fresh) = get(pool, &row.project_id, &row.id)
            .await
            .ok()
            .flatten()
            .map(|row| row.input_key)
            .filter(|fresh| !fresh.is_empty() && *fresh != key)
        {
            key = fresh;
            result = fetch_bundle(cfg, work, &key, &row.sha).await;
        }
    }
    result.map_err(|e| anyhow::anyhow!("pinned build input {key} is unavailable: {e:#}"))
}

/// Download one bundle and check out exactly its pinned sha. There is
/// deliberately no fallback to a live ref or mirror: the input is the pin.
async fn fetch_bundle(cfg: &Config, work: &Path, key: &str, sha: &str) -> anyhow::Result<PathBuf> {
    let bare = work.join("repo.git");
    tokio::fs::create_dir_all(&bare).await?;
    let bare_arg = bare
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("bare path is not UTF-8"))?
        .to_string();
    exec::run_cmd(
        "git",
        &["init", "--bare", &bare_arg],
        Some(work),
        &[],
        Duration::from_secs(30),
    )
    .await?;
    let bundle = work.join("input.bundle");
    s3::s3_cp_download(cfg, &cfg.s3_uri(key), &bundle).await?;
    let bundle_arg = bundle
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("bundle path is not UTF-8"))?;
    exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", bare.display()),
            "fetch",
            bundle_arg,
            &format!("+{sha}:refs/build-check/tip"),
        ],
        Some(work),
        &[],
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| anyhow::anyhow!("bundle does not contain {sha}: {e:#}"))?;
    let src = work.join("src");
    source::checkout_into(&bare, "refs/build-check/tip", &src).await?;
    Ok(src)
}

/// Pin the exact source of one build into a runner-owned object before the
/// request is accepted. The caller holds the app's WAL lock, so pushes,
/// server-side ref moves, rename and delete cannot interleave: the source
/// either exists now (and is copied) or the admission fails.
pub async fn pin_input(
    state: &crate::AppState,
    app: &App,
    build_id: &str,
    source_ref: &str,
    sha: &str,
    key: &str,
) -> anyhow::Result<()> {
    // The ref move's own bundle is the cheapest source: copy it server-side
    // while the lock is held (prune cannot remove it under us).
    let tip_key = format!("git/{}/{}/{}.bundle", app.slug, source_ref, sha);
    if s3::s3_object_exists(&state.config, &state.config.s3_bucket, &tip_key).await {
        s3::s3_copy_key(&state.config, &state.config.s3_bucket, &tip_key, key).await?;
        return Ok(());
    }
    // Server-side commits lay the bundle asynchronously or prune it with the
    // next ref move; the push mirror holds the objects but has no bundle
    // file, so build one from it (under the same lock).
    let bare = git_http::http_bare(&state.config, &app.slug);
    let git_dir = format!("--git-dir={}", bare.display());
    exec::run_cmd(
        "git",
        &[&git_dir, "cat-file", "-e", sha],
        None,
        &[],
        Duration::from_secs(10),
    )
    .await
    .map_err(|e| anyhow::anyhow!("commit {sha} is not available in the project mirror: {e:#}"))?;
    // `git bundle create <file> <sha>` refuses a raw revision ("empty
    // bundle"); bundle a named temporary ref under the pushed refs, then drop
    // it (the WAL lock excludes any concurrent ref move).
    let pin_ref = format!("refs/build-checks/pin-{build_id}");
    exec::run_cmd(
        "git",
        &[&git_dir, "update-ref", &pin_ref, sha],
        None,
        &[],
        Duration::from_secs(10),
    )
    .await?;
    let tmp = std::env::temp_dir().join(format!("noite-build-input-{}", new_id()));
    let tmp_arg = tmp
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("temporary path is not UTF-8"))?
        .to_string();
    let bundled = exec::run_cmd(
        "git",
        &[&git_dir, "bundle", "create", &tmp_arg, &pin_ref],
        None,
        &[],
        Duration::from_secs(120),
    )
    .await;
    let _ = exec::run_cmd(
        "git",
        &[&git_dir, "update-ref", "-d", &pin_ref],
        None,
        &[],
        Duration::from_secs(10),
    )
    .await;
    let result = match bundled {
        Ok(_) => s3::s3_cp_upload(&state.config, &tmp, key).await,
        Err(e) => Err(e),
    };
    let _ = tokio::fs::remove_file(&tmp).await;
    result.map(|_| ())
}

/// The worker's [`BuildLog`]: every line goes to the bounded row log, and a
/// row closed by another writer (delete, sweep) aborts the run.
struct RowLog<'a> {
    pool: &'a SqlitePool,
    id: String,
}

#[async_trait::async_trait]
impl BuildLog for RowLog<'_> {
    async fn step(&mut self, step: &'static str, detail: &str) -> anyhow::Result<()> {
        self.log(&format!("▸ {step}: {detail}\n")).await
    }

    async fn log(&mut self, text: &str) -> anyhow::Result<()> {
        if append_log(self.pool, &self.id, text).await? {
            Ok(())
        } else {
            anyhow::bail!("build row {} was closed by another writer", self.id)
        }
    }

    async fn output(&mut self, out: &str) -> anyhow::Result<()> {
        let out = crate::deploy::lifecycle::strip_ansi(out);
        let tail = crate::deploy::lifecycle::tail_utf8(out.trim_end(), STEP_OUTPUT_TAIL);
        if tail.is_empty() {
            return Ok(());
        }
        self.log(&format!("{tail}\n")).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_log_advances_seq_base_by_dropped_lines() {
        let head = "one\ntwo\nthree\n";
        let big = format!("{head}{}\n", "x".repeat(LOG_CAP_BYTES));
        let (tail, base, over) = bounded_log("", 0, &big);
        assert!(over);
        assert_eq!(base, 3, "three complete lines dropped before the cut");
        assert!(tail.len() <= LOG_CAP_BYTES);
        // Appending more while the cut still lands inside the same long line
        // drops no newline and keeps the base stable.
        let (tail2, base2, over2) = bounded_log(&tail, base, "four\n");
        assert!(over2);
        assert_eq!(base2, 3);
        assert!(tail2.ends_with("four\n"));
        // Line 4 is the partial x-line (base + 1); line 5 is `four`.
        let seqs: Vec<i64> = tail2
            .lines()
            .enumerate()
            .map(|(i, _)| base2 + i as i64 + 1)
            .collect();
        assert_eq!(seqs.last().copied(), Some(5));
    }
}
