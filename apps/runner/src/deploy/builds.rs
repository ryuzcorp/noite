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
//! ref is mutable (a force-push moves it, a draft delete removes it), so a
//! queued build that re-resolved the ref could build newer bytes or nothing
//! at all. `pin_input` pushes the exact commit to a hidden, per-build ref
//! (`refs/noite/builds/<build-id>`) in the project's repo on the platform
//! node while holding the app's WAL lock — the same lock pushes and delete
//! take — and the worker fetches only that sha from the node. A missing
//! input fails closed (`stale`); it never falls back to the live ref. The
//! pin is deleted when the row turns terminal (and by the sweep if a crash
//! beat that).
//!
//! Bounds: the log keeps a 64 KiB UTF-8 tail (`log_truncated` records the
//! drop), a run is cut at [`build_lifetime`], a queued row is failed after
//! [`QUEUE_MAX_SECS`], at most [`MAX_ACTIVE_PER_PROJECT`] builds may be
//! queued/running per project, and a runner restart marks every `running`
//! row `stale` while queued rows resume from their pinned input. Terminal
//! rows are receipts with a documented [`RECEIPT_TTL_SECS`] read horizon.
//!
//! Quiescence: pins are keyed by project id (never the slug), so a rename
//! cannot orphan them — a queued or running check survives a move — and the
//! worker writes no serving state. Admission takes the WAL lock (so a
//! delete cannot interleave the pin) and `db::delete_app` removes this
//! project's rows, so a delete always wins.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;

use crate::config::Config;
use crate::deploy::{self, BuildLog, DeployTarget};
use crate::models::{now_iso, App};
use crate::{
    deploy::source,
    host::exec,
    source::{identity, mirror, platform, proxy},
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
/// Bucket prefix that once held the immutable per-build input bundles.
/// Nothing writes here any more (pins live on the platform node); the
/// purge and rename sweeps keep draining it so pre-upgrade leftovers do not
/// leak.
pub const INPUT_PREFIX: &str = "build-checks";
/// Namespace of the hidden per-build pin refs in a project's node repo.
/// Pin refs are operational, never source: transfer export filters them out
/// and the deploy loop ignores tips for refs nothing tracks.
pub const PIN_REF_PREFIX: &str = "refs/noite/builds/";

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
    /// Requested post-build check script (`POST .../builds` `script`): the
    /// package.json script name. `None` when no script was requested (and on
    /// every pre-313 row): no script runs.
    pub script_name: Option<String>,
    /// That script's outcome. `None` matches `script_name`; `pending` while
    /// it never ran (queued, the build failed first, or the run was
    /// interrupted) — never a substituted result.
    pub script_status: Option<String>,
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

/// The hidden node ref pinning one build's input. Stored in the row's
/// `input_key` column (same lifecycle: set at admission, cleared when the
/// pin is deleted) and keyed by build id only, so a rename never orphans it.
pub fn pin_ref(build_id: &str) -> String {
    format!("{PIN_REF_PREFIX}{build_id}")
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
/// `truncated` marks step output that already dropped head bytes, so the
/// row's truncation flag survives even when the kept tail plus the lines
/// before it stay under the row cap.
pub async fn append_log(
    pool: &SqlitePool,
    id: &str,
    text: &str,
    truncated: bool,
) -> sqlx::Result<bool> {
    let Some((log, was_truncated, seq_base)): Option<(String, i64, i64)> =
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
    .bind(if over || truncated { 1 } else { was_truncated })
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
/// deleted. `truncated` marks a terminal text that already dropped head
/// bytes (a failed step's bounded tail), so the flag survives even when the
/// kept tail stays under the row cap.
pub async fn close(
    pool: &SqlitePool,
    id: &str,
    status: &str,
    error: Option<&str>,
    text: &str,
    truncated: bool,
) -> sqlx::Result<bool> {
    let Some((log, was_truncated, seq_base)): Option<(String, i64, i64)> =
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
    .bind(if over || truncated { 1 } else { was_truncated })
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

/// Record one check script's outcome on a running row: `Applied` (`true`)
/// when the row was still `running`, `Refused` (`false`) when a sweep or
/// restart already closed it — a refused write leaves `pending` (no result)
/// instead of attaching an outcome to an abandoned attempt.
pub(crate) async fn set_script_status(
    pool: &SqlitePool,
    id: &str,
    status: &str,
) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE project_build SET script_status = ? WHERE id = ? AND status = 'running'",
    )
    .bind(status)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Cap on one failing script's carried output: the worker tails the whole
/// terminal detail to 24 KiB, so a bounded script tail keeps the `<name>
/// failed` head — and the exact error summary — intact no matter how chatty
/// the script was. The output still closes the log.
const SCRIPT_DETAIL_CAP: usize = 20 * 1024;

/// The `script_status` vocabulary. `pending` means the script has no result:
/// the row never reached it (queued, the build failed first), the run was
/// interrupted, or the run's time budget ran out around it (restart,
/// lifetime cut) — never a substituted result.
pub const SCRIPT_PENDING: &str = "pending";
/// The script exited zero after the build validated.
pub const SCRIPT_PASSED: &str = "passed";
/// The script ran and failed (or left the validated deploy root unusable):
/// the build fails with it.
pub const SCRIPT_FAILED: &str = "failed";
/// `package.json` names no such script: the build alone decides.
pub const SCRIPT_MISSING: &str = "missing";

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
    cleanup_worktrees(
        cfg,
        Duration::from_secs(u64::try_from(lifetime + 60).unwrap_or(u64::MAX)),
    )
    .await;
}

/// Delete the pin ref of terminal rows (finished a minute ago or more, so
/// the worker's own delete is never raced) and clear its key. A failed
/// delete keeps the key for the next sweep. Rows admitted before the
/// Artifacts move carry a stale `build-checks/` key: their pin ref never
/// existed, so the unpin converges immediately and clears it (the
/// pre-upgrade S3 object itself is left for the slug purge).
async fn cleanup_terminal_inputs(pool: &SqlitePool, cfg: &Config) {
    let cut = (chrono::Utc::now() - chrono::Duration::seconds(60))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rows: Vec<(String, String)> = match sqlx::query_as(
        "SELECT id, project_id FROM project_build \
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
    for (id, project_id) in rows {
        match unpin_input(pool, cfg, &project_id, &id).await {
            Ok(()) => {
                let _ = sqlx::query("UPDATE project_build SET input_key = '' WHERE id = ?")
                    .bind(&id)
                    .execute(pool)
                    .await;
            }
            Err(e) => {
                tracing::warn!(build_id = %id, error = %format!("{e:#}"), "build worker: pin delete failed; retrying next sweep")
            }
        }
    }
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
                    if let Err(e) = exec::remove_tree_rm(path.clone()).await {
                        tracing::warn!(path = %path.display(), error = %format!("{e:#}"), "build worker: stale worktree wipe failed");
                    }
                }
            }
        }
    }
}

/// Boot sweep: leftover deploy worktrees of earlier failures or crashes. A
/// deploy worktree is `builds/<slug>/<millis>` (a bare epoch-millis name from
/// the deploy path); build-check dirs carry a `-build-check` suffix plus the
/// [`WORK_MARKER`] and belong to the age-based [`cleanup_worktrees`] sweep.
/// Nothing else lives under `builds/` — app data the live version uses sits
/// beside it (`repos/`, `fleets/`, `cache/`, `envs/`, `git-http/`,
/// `projects/`), and CI scratch lives in `ci-runs/` — so a bare-digits name
/// under `builds/<slug>/` is always a dead per-run directory, never live
/// state. Symlinks never match (the type check does not follow), and the
/// removal itself refuses a non-runner-owned parent.
pub(crate) async fn sweep_leftover_deploy_worktrees(cfg: &Config) {
    sweep_leftover_deploy_worktrees_under(&exec::work_root(cfg).join("builds")).await;
}

/// [`sweep_leftover_deploy_worktrees`] over an explicit `builds/` dir:
/// tests point it at scratch instead of the configured work root.
pub(crate) async fn sweep_leftover_deploy_worktrees_under(root: &Path) {
    let Ok(mut slugs) = tokio::fs::read_dir(&root).await else {
        return;
    };
    let mut swept = 0u64;
    while let Ok(Some(slug)) = slugs.next_entry().await {
        if !slug.file_type().await.is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(mut runs) = tokio::fs::read_dir(slug.path()).await else {
            continue;
        };
        while let Ok(Some(run)) = runs.next_entry().await {
            let name = run.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if !run.file_type().await.is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = run.path();
            match exec::remove_tree_rm(path.clone()).await {
                Ok(()) => swept += 1,
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %format!("{e:#}"), "boot sweep: deploy worktree wipe failed");
                }
            }
        }
    }
    if swept > 0 {
        tracing::info!(swept, "boot sweep: removed leftover deploy worktrees");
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
                false,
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
                false,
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
                false,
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
            let _ = close(pool, &row.id, SUCCESS, None, text, false).await;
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
                crate::host::exec::step_truncated(&e),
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
                false,
            )
            .await;
        }
    }
    cleanup_after_run(pool, cfg, &app, &row, &work.path).await;
}

/// Worktree/cache cleanup plus the pin delete the sweep would otherwise
/// retry. A failed delete keeps the key for the sweep.
async fn cleanup_after_run(
    pool: &SqlitePool,
    cfg: &Config,
    app: &App,
    row: &BuildRow,
    work: &Path,
) {
    if let Err(e) = exec::remove_tree_rm(work.to_path_buf()).await {
        tracing::warn!(work = %work.display(), error = %format!("{e:#}"), "build worker: worktree wipe failed");
    }
    if let Err(e) =
        exec::prune_build_cache(&exec::build_cache_dir(cfg, &app.slug), cfg.build_cache_mb).await
    {
        tracing::warn!(slug = %app.slug, error = %format!("{e:#}"), "build worker: cache prune failed");
    }
    let key: Option<String> =
        sqlx::query_scalar("SELECT input_key FROM project_build WHERE id = ?")
            .bind(&row.id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    if key.as_deref().filter(|k| !k.is_empty()).is_none() {
        return;
    }
    if let Err(e) = unpin_input(pool, cfg, &row.project_id, &row.id).await {
        tracing::warn!(build_id = %row.id, error = %format!("{e:#}"), "build worker: pin delete failed; sweep retries");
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
    // Every branch below persists the measurement through `persist_stage_ms`
    // (the stage alone on early exits, stage plus script time once a script
    // ran), so no write happens here: one write per outcome, never two.
    let staged = match staged_res {
        Ok(staged) => staged,
        // The build failed before any script could run: the script stays
        // `pending` (no result) and the build fails on its own merit. A
        // script must never rescue a failed build, so it never runs here.
        Err(e) => {
            persist_stage_ms(pool, row, stage_ms).await;
            return Err(e);
        }
    };
    // Deploy-root parity: the exact containment rule the deploy applies
    // after taking the tree back (canonical root inside the worktree, no
    // symlinked config), so a tree the check calls ok is one the deploy would
    // also accept. The base is the verified pin, never a fresh resolution.
    let src_root = staged.src.verify()?;
    let root = match deploy::contained_deploy_root(&src_root, &staged.deploy_root) {
        Ok(root) => root,
        Err(e) => {
            persist_stage_ms(pool, row, stage_ms).await;
            return Err(e);
        }
    };
    if let Some(name) = row.script_name.as_deref() {
        // The build's own time persists before the script runs: a cut keeps
        // the earned measurement, and the total below covers every observed
        // outcome (passed, missing, quota, error).
        persist_stage_ms(pool, row, stage_ms).await;
        // The script runs after the build validated, through the pinned
        // source and the same guards as the build steps (per-app uid,
        // build cgroup, filtered env, step timeout, work quota, cache
        // rules): tenant code with no new privileges. Its time counts as
        // build time. A lifetime cut drops this future like any other
        // step — the step guard reaps it — and the receipt stays `stale`.
        let script_start = std::time::Instant::now();
        let outcome = run_check_script(cfg, work, &staged, &mut log, name).await;
        let script_ms: i64 = script_start
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(i64::MAX);
        stage_ms = Some(stage_ms.unwrap_or(0).saturating_add(script_ms));
        persist_stage_ms(pool, row, stage_ms).await;
        let outcome = outcome?;
        match outcome {
            ScriptOutcome::Passed { out, truncated } => {
                set_script_status(pool, &row.id, SCRIPT_PASSED).await?;
                log.output(&out, truncated).await?;
            }
            ScriptOutcome::Missing(reason) => {
                set_script_status(pool, &row.id, SCRIPT_MISSING).await?;
                log.log(&format!("{reason}\n")).await?;
            }
            ScriptOutcome::Failed { detail, truncated } => {
                set_script_status(pool, &row.id, SCRIPT_FAILED).await?;
                let tail =
                    crate::deploy::lifecycle::tail_utf8(detail.trim_end(), SCRIPT_DETAIL_CAP);
                // Carried as a step error so the terminal close still marks
                // the row truncated: the detail above is already a bounded
                // tail of a bounded tail.
                return Err(crate::host::exec::StepError {
                    message: format!("{name} failed\n{tail}"),
                    truncated,
                }
                .into());
            }
        }
        // The script must not change what the receipt says about the build:
        // the pinned source must still verify afterwards, over the same
        // validated root. A script that deleted or smuggled out the deploy
        // root fails the check with it, exactly like a failing script.
        if let Err(e) = staged.src.verify().and_then(|_| {
            deploy::contained_deploy_root(&src_root, &root)?;
            Ok(())
        }) {
            set_script_status(pool, &row.id, SCRIPT_FAILED).await?;
            return Err(anyhow::anyhow!(
                "{name} failed\nscript {name} left the deploy root unusable: {e:#}"
            ));
        }
    } else {
        persist_stage_ms(pool, row, stage_ms).await;
    }
    log.log(&format!("✓ build: {}\n", root.display())).await?;
    Ok(())
}

/// Record the measured tenant builder stage (now including any check script
/// time) on the running row before the worker closes it. Guarded to an
/// in-flight row: a sweep that already closed it (or a restart) leaves NULL
/// (unknown) instead of 0.
async fn persist_stage_ms(pool: &SqlitePool, row: &BuildRow, stage_ms: Option<i64>) {
    if let Some(ms) = stage_ms {
        if let Err(e) = set_build_stage_ms(pool, &row.id, ms).await {
            tracing::warn!(
                build_id = %row.id,
                error = %format!("{e:#}"),
                "build check: stage measurement not persisted"
            );
        }
    }
}

/// What a requested check script resolved to. The output rides along so the
/// caller decides where it lands: a passed script's output joins the running
/// log under the step caps, while a failed script's output is returned for
/// the terminal close — last in the log, so the bounded tail keeps it.
enum ScriptOutcome {
    Passed { out: String, truncated: bool },
    Missing(String),
    Failed { detail: String, truncated: bool },
}

/// Run one requested check script through the pinned source and the same
/// guards as the build steps: the manifest is read through `tenant_read`
/// (regular files only, capped, never blocking — a symlink, fifo or huge
/// file fails the read instead of hanging the worker), the manager is
/// detected from that manifest (lockfile sniffing reads capped prefixes,
/// never follows links), and the step runs in the pinned checkout through
/// `contained_step_cwd` in the build step's own sandbox (per-app uid/gid,
/// build cgroup, filtered env, persistent cache). `name` is a validated
/// script *name* passed as an argv element, never through a shell; deploys
/// never call this (only a build check that asked for a script does).
///
/// With `noite.ci.yaml` the script runs the same way: the CI workflow
/// replaced install/build but left the same sandbox, manager and worktree,
/// so the named script runs under the same containment. `missing` is only
/// for a tree whose manifest names no such script (or no manifest at all)
/// — then the build alone decides, with a log line saying why.
async fn run_check_script<L: deploy::BuildLog + ?Sized>(
    cfg: &Config,
    work: &Path,
    staged: &deploy::BuildStage,
    log: &mut L,
    name: &str,
) -> anyhow::Result<ScriptOutcome> {
    // The pinned base, re-verified: a tree replaced or relinked under the
    // build refuses here, before anything reads from it.
    let src_root = staged.src.verify()?;
    // The manifest read is the runner's own capped regular-file read: a
    // symlink, fifo, oversized or non-UTF-8 file fails it instead of hanging
    // the worker or misdirecting the manager. Only a missing file is
    // `missing`; anything else fails the check like a failed build.
    let package = match deploy::read_package_json(&src_root).await? {
        Some(package) if deploy::has_script(&package, name) => package,
        Some(_) => {
            return Ok(ScriptOutcome::Missing(format!(
                "script {name} is missing from package.json; skipping"
            )));
        }
        None => {
            return Ok(ScriptOutcome::Missing(format!(
                "script {name} is missing: no package.json names it; skipping"
            )));
        }
    };
    let manager = deploy::package_manager::detect(&src_root, &package);
    let (program, args) = manager.run(name);
    log.step("script", &format!("{} run {name}", manager.name))
        .await?;
    let step_env: Vec<(&str, &str)> = staged
        .step_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let sb = crate::host::exec::Sandbox {
        uid: staged.uid,
        gid: staged.gid,
        env: &step_env,
        cache: Some(&staged.cache),
        cgroup: staged.cgroup.as_deref(),
        fail_closed: cfg.tenancy.is_cloud(),
    };
    // The step's working directory resolves against the pin and refuses
    // anything outside the checkout, like every build step.
    let cwd = crate::host::exec::contained_step_cwd(&staged.src, &src_root)?;
    match crate::host::exec::run_sandboxed(
        program,
        &args,
        &cwd,
        &sb,
        std::time::Duration::from_secs(cfg.build_timeout_s),
    )
    .await
    {
        Ok(out) => {
            // A script that exits 0 but blows the work quota still fails
            // the check with it (`failed`, never `pending`): its writes
            // are as much its outcome as its own exit code.
            if let Err(e) = crate::host::exec::check_work_quota(work, cfg.build_max_mb) {
                return Ok(ScriptOutcome::Failed {
                    detail: format!("script {name} exceeded the work quota: {e:#}"),
                    truncated: out.truncated,
                });
            }
            Ok(ScriptOutcome::Passed {
                out: out.stdout,
                truncated: out.truncated,
            })
        }
        // The script failed: carry its own output (stdout first, then
        // stderr, as the step reports) for the terminal close. The close
        // puts it last in the log, so the bounded tail preserves it instead
        // of truncating it away. The truncation flag rides along so the
        // terminal close still marks the row.
        Err(e) => Ok(ScriptOutcome::Failed {
            detail: format!("{e:#}"),
            truncated: crate::host::exec::step_truncated(&e),
        }),
    }
}

/// Fetch the pinned sha from the platform node into a private bare mirror
/// and check out exactly it. There is deliberately no fallback to a live
/// ref: the input is the pin, and a sha the node cannot serve fails the
/// build (`stale`, unknown outcome) instead of building different bytes.
pub(crate) async fn fetch_pinned(
    pool: &SqlitePool,
    cfg: &Config,
    row: &BuildRow,
    work: &Path,
) -> anyhow::Result<PathBuf> {
    let bare = work.join("repo.git");
    let Some(bare_arg) = bare.to_str() else {
        anyhow::bail!("bare path is not UTF-8: {}", bare.display());
    };
    tokio::fs::create_dir_all(&bare).await?;
    exec::run_cmd(
        "git",
        &["init", "--bare", bare_arg],
        Some(work),
        &[],
        Duration::from_secs(30),
    )
    .await?;
    let dir = format!("--git-dir={}", bare.display());
    // `^{commit}` forces object resolution: a bare `--verify <sha>` echoes
    // any well-formed sha without touching the object store.
    let known = crate::deploy::fetch::rev_parse_commit(&dir, &row.sha).await;
    if !known {
        let token = platform::platform_operator_token(pool, cfg)
            .await
            .map_err(|e| anyhow::anyhow!("build input has no operator token: {e:#}"))?;
        mirror::fetch_sha(cfg, &token, &row.project_id, &bare, &row.sha)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "pinned build input {} ({}) is unavailable: {e:#}",
                    row.input_key,
                    row.sha
                )
            })?;
    }
    let src = work.join("src");
    source::checkout_into(&bare, &row.sha, &src).await?;
    Ok(src)
}

/// Pin the exact source of one build on the platform node before the request
/// is accepted: push `<sha>` to the hidden per-build ref with the admin
/// push policy, so the objects are servable by hash even after the draft
/// ref moves or is deleted. The caller holds the app's WAL lock, so a
/// delete cannot interleave: the source either pins now or the admission
/// fails. A retried admission for the same build id converges (the push is
/// a create-or-fast-forward of a ref only this pin writes), and the worker
/// deletes the ref when the row turns terminal.
pub async fn pin_input(
    pool: &SqlitePool,
    cfg: &Config,
    app_id: &str,
    bare: &Path,
    build_id: &str,
    sha: &str,
) -> anyhow::Result<()> {
    if sha.len() > 64 || sha.len() < 7 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        anyhow::bail!("refusing to pin non-sha {sha:?}");
    }
    platform::ensure_repo(pool, cfg, app_id).await?;
    let token = platform::platform_operator_token(pool, cfg).await?;
    push_pin(
        &mirror::project_remote(cfg, app_id),
        &token,
        bare,
        build_id,
        sha,
    )
    .await
}

/// Delete one build's pin ref on the platform node. An already-absent ref
/// (and a repo the purge already deleted) converges the retry the same way:
/// both read as success, never as an error to retry.
pub async fn unpin_input(
    pool: &SqlitePool,
    cfg: &Config,
    app_id: &str,
    build_id: &str,
) -> anyhow::Result<()> {
    let host = platform::host_client(pool, cfg).await?;
    let name = identity::repo_name(app_id);
    let pin = pin_ref(build_id);
    let present = match host.list_refs(identity::NAMESPACE, &name, Some(&pin)).await {
        Ok(list) => list.refs.iter().any(|r| r.name == pin),
        Err(e) if e.is_not_found() => return Ok(()),
        Err(e) => return Err(anyhow::anyhow!("pin lookup failed: {e}")),
    };
    if !present {
        return Ok(());
    }
    let token = platform::platform_operator_token(pool, cfg).await?;
    // The delete carries no objects, so any existing directory works as the
    // spawn cwd; the platform state dir may not exist in tests.
    delete_pin(
        &mirror::project_remote(cfg, app_id),
        &token,
        &std::env::temp_dir(),
        build_id,
    )
    .await
}

/// Push `<sha>` to the hidden per-build ref over smart-HTTP, carrying the
/// operator token as a Bearer extra header (never in the URL) and the admin
/// push policy, so creates and force-updates of the pin land while plain
/// pushes stay fast-forward-only. `remote` is the node's smart-HTTP repo
/// URL in production and a plain repo path in tests (the headers are
/// harmless off HTTP).
pub(crate) async fn push_pin(
    remote: &str,
    token: &str,
    bare: &Path,
    build_id: &str,
    sha: &str,
) -> anyhow::Result<()> {
    let Some(bare_arg) = bare.to_str() else {
        anyhow::bail!("bare path is not UTF-8: {}", bare.display());
    };
    exec::run_cmd(
        "git",
        &[
            "-C",
            bare_arg,
            "-c",
            &format!("http.extraHeader={}", mirror::auth_header(token)),
            "-c",
            &format!(
                "http.extraHeader={}: {}",
                proxy::PUSH_POLICY_HEADER,
                proxy::PushPolicy::Any.header_value()
            ),
            "push",
            remote,
            &format!("{sha}:{}", pin_ref(build_id)),
        ],
        None,
        &[],
        Duration::from_secs(120),
    )
    .await
    .map_err(|e| anyhow::anyhow!("pin push failed: {e:#}"))?;
    Ok(())
}

/// Delete the hidden per-build ref over smart-HTTP (same auth as the pin
/// push). A ref the node never had fails the push, so callers check first
/// with `list_refs` and treat absence as success.
pub(crate) async fn delete_pin(
    remote: &str,
    token: &str,
    cwd: &Path,
    build_id: &str,
) -> anyhow::Result<()> {
    // A delete-only push carries no objects, but git still needs a repo
    // context for discovery: seed a scratch bare repo under `cwd` so the
    // push never depends on the ambient working directory being a checkout.
    let scratch = cwd.join(format!("pin-del-{build_id}"));
    let _ = std::fs::remove_dir_all(&scratch);
    exec::run_cmd(
        "git",
        &["init", "--bare", "-q", &scratch.to_string_lossy()],
        Some(cwd),
        &[],
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| anyhow::anyhow!("pin delete scratch failed: {e:#}"))?;
    let out = exec::run_cmd(
        "git",
        &[
            "-C",
            &scratch.to_string_lossy(),
            "-c",
            &format!("http.extraHeader={}", mirror::auth_header(token)),
            "-c",
            &format!(
                "http.extraHeader={}: {}",
                proxy::PUSH_POLICY_HEADER,
                proxy::PushPolicy::Any.header_value()
            ),
            "push",
            remote,
            &format!(":{}", pin_ref(build_id)),
        ],
        Some(cwd),
        &[],
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| anyhow::anyhow!("pin delete failed: {e:#}"));
    let _ = std::fs::remove_dir_all(&scratch);
    out?;
    Ok(())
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
        if append_log(self.pool, &self.id, text, false).await? {
            Ok(())
        } else {
            anyhow::bail!("build row {} was closed by another writer", self.id)
        }
    }

    async fn output(&mut self, out: &str, truncated: bool) -> anyhow::Result<()> {
        let out = crate::deploy::lifecycle::strip_ansi(out);
        let tail = crate::deploy::lifecycle::tail_utf8(out.trim_end(), STEP_OUTPUT_TAIL);
        // A step whose output trims to nothing still lands the flag when it
        // dropped head bytes (whitespace floods): the empty append changes
        // no bytes but marks the row truncated.
        let text = if tail.is_empty() {
            if !truncated {
                return Ok(());
            }
            String::new()
        } else {
            format!("{tail}\n")
        };
        if append_log(self.pool, &self.id, &text, truncated).await? {
            Ok(())
        } else {
            anyhow::bail!("build row {} was closed by another writer", self.id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::transfer::fakenode::FakeNode;

    /// Whether the build sandbox can reach a package manager: sandboxed
    /// steps run with the runner's explicit `PATH`
    /// (`/usr/local/bin:/usr/bin:/bin`), so only a manager installed there
    /// — as in the image — can run. Workstations (and CI's cargo lane) keep
    /// their managers elsewhere; execution tests skip there and the e2e
    /// image lane (`e2e/specs/build-checks.spec.ts`) carries the coverage.
    fn sandbox_manager_available() -> bool {
        ["/usr/local/bin/bun", "/usr/bin/bun", "/bin/bun"]
            .iter()
            .any(|p| std::path::Path::new(p).is_file())
    }

    macro_rules! require_sandbox_manager {
        () => {
            if !sandbox_manager_available() {
                eprintln!(
                    "SKIP: no bun in the build sandbox PATH; see e2e/specs/build-checks.spec.ts"
                );
                return;
            }
        };
    }

    /// A worktree fixture: `package.json` plus `files` (relative paths,
    /// parents created), standing in for the worker's fetched source. A
    /// `None` manifest writes no `package.json` at all (a tree with nothing
    /// to install or build).
    fn write_tree(src: &std::path::Path, package_json: Option<&str>, files: &[(&str, &str)]) {
        std::fs::create_dir_all(src).expect("src dir");
        if let Some(manifest) = package_json {
            std::fs::write(src.join("package.json"), manifest).expect("package.json");
        }
        for (name, text) in files {
            let path = src.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("fixture parent");
            }
            std::fs::write(&path, text).expect("fixture file");
        }
    }

    /// Insert a `running` build row carrying `script`, for direct `run_build`
    /// tests (no fetch, no worker): the row `run_build` reads and writes.
    async fn insert_running_row(
        h: &Harness,
        app: &App,
        id: &str,
        script: Option<&str>,
    ) -> BuildRow {
        let now = now_iso();
        let status = script.map(|_| SCRIPT_PENDING);
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, \
              created_at, updated_at, started_at, script_name, script_status) \
             VALUES (?, ?, 'refs/drafts/d1', ?, '', 'running', '', 0, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(&app.id)
        .bind("a".repeat(40))
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .bind(script)
        .bind(status)
        .execute(&h.state.pool)
        .await
        .expect("running row");
        BuildRow {
            id: id.to_string(),
            project_id: app.id.clone(),
            source_ref: "refs/drafts/d1".to_string(),
            sha: "a".repeat(40),
            input_key: String::new(),
            status: "running".to_string(),
            error: None,
            log: String::new(),
            log_truncated: 0,
            log_seq_base: 0,
            created_at: now.clone(),
            updated_at: now.clone(),
            started_at: Some(now),
            finished_at: None,
            script_name: script.map(str::to_string),
            script_status: status.map(str::to_string),
        }
    }

    async fn row_state(
        h: &Harness,
        id: &str,
    ) -> (String, Option<String>, Option<String>, Option<i64>, String) {
        sqlx::query_as(
            "SELECT status, script_name, script_status, build_stage_ms, log \
             FROM project_build WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&h.state.pool)
        .await
        .expect("row state")
    }

    /// Pin, fetch and unpin through the hermetic fake node: the admission
    /// push lands a hidden ref carrying the exact sha (with the admin
    /// policy), the worker fetches that sha into a private mirror, and the
    /// terminal cleanup deletes the ref again.
    #[tokio::test]
    async fn pin_fetch_and_unpin_round_trip_through_fake_node() {
        let node = FakeNode::spawn().await;
        let port = node.port();
        let h = Harness::with_config(move |cfg| {
            cfg.source_listen_port = port;
            cfg.source_internal_port = port;
        })
        .await;
        let app = h.seed_app("builds-pin-rt").await;
        // A local bare repo holding one commit, standing in for the draft
        // mirror the admission resolved.
        let work = h.dir.join("pin-rt");
        std::fs::create_dir_all(&work).unwrap();
        let seed = work.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        std::fs::write(seed.join("main.ts"), "export const a = 1;\n").unwrap();
        blocking_git(&seed, &["init", "-q", "--initial-branch=main", "."]).await;
        blocking_git(&seed, &["add", "-A"]).await;
        blocking_git(&seed, &["commit", "-qm", "seed"]).await;
        let sha = blocking_git(&seed, &["rev-parse", "HEAD"]).await;
        let bare = work.join("mirror.git");
        std::fs::create_dir_all(&bare).unwrap();
        blocking_git(&seed, &["init", "--bare", "-q", bare.to_str().unwrap()]).await;
        blocking_git(
            &bare,
            &[
                "fetch",
                "--quiet",
                seed.to_str().unwrap(),
                "+refs/heads/main:refs/heads/main",
            ],
        )
        .await;

        let build_id = crate::models::new_id();
        pin_input(
            &h.state.pool,
            &h.state.config,
            &app.id,
            &bare,
            &build_id,
            &sha,
        )
        .await
        .expect("pin pushes the sha to a hidden ref");
        let repo = identity::repo_name(&app.id);
        assert_eq!(
            node.refs("noite", &repo)
                .get(&pin_ref(&build_id))
                .map(String::as_str),
            Some(sha.as_str()),
            "the pin carries the exact sha"
        );
        assert!(
            node.seen_policies()
                .iter()
                .any(|(_, policy)| policy == "any"),
            "the pin push carries the admin policy"
        );

        // The worker fetches exactly the pinned sha into a private mirror.
        let row = BuildRow {
            id: build_id.clone(),
            project_id: app.id.clone(),
            source_ref: "refs/drafts/d1".to_string(),
            sha: sha.clone(),
            input_key: pin_ref(&build_id),
            status: "running".to_string(),
            error: None,
            log: String::new(),
            log_truncated: 0,
            log_seq_base: 0,
            created_at: now_iso(),
            updated_at: now_iso(),
            started_at: None,
            finished_at: None,
            script_name: None,
            script_status: None,
        };
        let fetch_work = work.join("fetch");
        std::fs::create_dir_all(&fetch_work).unwrap();
        let src = fetch_pinned(&h.state.pool, &h.state.config, &row, &fetch_work)
            .await
            .expect("the pinned sha fetches from the node");
        assert_eq!(
            std::fs::read_to_string(src.join("main.ts")).unwrap(),
            "export const a = 1;\n"
        );

        // Terminal cleanup deletes the pin; a second delete converges.
        unpin_input(&h.state.pool, &h.state.config, &app.id, &build_id)
            .await
            .expect("unpin deletes the ref");
        assert!(
            !node.refs("noite", &repo).contains_key(&pin_ref(&build_id)),
            "the pin ref is gone"
        );
        unpin_input(&h.state.pool, &h.state.config, &app.id, &build_id)
            .await
            .expect("a second unpin converges");
    }

    /// Real-node pin round trip (`CELLO_BIN`): pin a sha, fetch it by hash
    /// while the pin is live, check out exactly the pinned tree, then
    /// delete the pin (twice: the delete converges). Skips without a binary.
    #[tokio::test]
    async fn pin_fetch_and_unpin_round_trip_on_the_real_node() {
        let Some(bin) = crate::source::tests::real_node_bin() else {
            eprintln!("SKIP pin round trip: set CELLO_BIN to a 0.8 artifacts-host cello binary");
            return;
        };
        let listen = crate::source::tests::free_port();
        let internal = crate::source::tests::free_port();
        let h = Harness::with_config(move |cfg| {
            cfg.source_listen_port = listen;
            cfg.source_internal_port = internal;
        })
        .await;
        // The runner's sealed token must equal the node's operator token.
        let token =
            crate::source::platform::platform_operator_token(&h.state.pool, &h.state.config)
                .await
                .expect("harness token");
        let (s3_endpoint, _s3) = crate::source::tests::spawn_stub_s3().await;
        let (webhook_url, _sink) = crate::source::tests::spawn_sink().await;
        let work = std::env::temp_dir().join(format!("noite-builds-pin-it-{}", std::process::id()));
        let _node = crate::source::tests::boot_node(
            &bin,
            crate::source::tests::NodeOpts {
                s3_endpoint: &s3_endpoint,
                webhook_url: &webhook_url,
                work: &work,
                token: &token,
                secret: "it-webhook-secret",
                ports: Some((listen, internal)),
            },
        )
        .await;
        let app = h.seed_app("builds-real-pin").await;
        let work = h.dir.join("pin-real");
        std::fs::create_dir_all(&work).unwrap();
        let seed = work.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        std::fs::write(seed.join("main.ts"), "export const a = 1;\n").unwrap();
        blocking_git(&seed, &["init", "-q", "--initial-branch=main", "."]).await;
        blocking_git(&seed, &["add", "-A"]).await;
        blocking_git(&seed, &["commit", "-qm", "seed"]).await;
        let sha = blocking_git(&seed, &["rev-parse", "HEAD"]).await;
        let bare = work.join("mirror.git");
        std::fs::create_dir_all(&bare).unwrap();
        blocking_git(&seed, &["init", "--bare", "-q", bare.to_str().unwrap()]).await;
        blocking_git(
            &bare,
            &[
                "fetch",
                "--quiet",
                seed.to_str().unwrap(),
                "+refs/heads/main:refs/heads/main",
            ],
        )
        .await;

        let build_id = crate::models::new_id();
        pin_input(
            &h.state.pool,
            &h.state.config,
            &app.id,
            &bare,
            &build_id,
            &sha,
        )
        .await
        .expect("pin pushes the sha to a hidden ref");
        let row = BuildRow {
            id: build_id.clone(),
            project_id: app.id.clone(),
            source_ref: "refs/drafts/d1".to_string(),
            sha: sha.clone(),
            input_key: pin_ref(&build_id),
            status: "running".to_string(),
            error: None,
            log: String::new(),
            log_truncated: 0,
            log_seq_base: 0,
            created_at: now_iso(),
            updated_at: now_iso(),
            started_at: None,
            finished_at: None,
            script_name: None,
            script_status: None,
        };
        let fetch_work = work.join("fetch");
        std::fs::create_dir_all(&fetch_work).unwrap();
        // The worker fetches while the pin is live (pins are deleted only
        // after the row turns terminal), exactly like the deploy fetch path.
        let src = fetch_pinned(&h.state.pool, &h.state.config, &row, &fetch_work)
            .await
            .expect("the pinned sha fetches from the node");
        assert_eq!(
            std::fs::read_to_string(src.join("main.ts")).unwrap(),
            "export const a = 1;\n"
        );
        // Terminal cleanup deletes the pin; a second delete converges.
        unpin_input(&h.state.pool, &h.state.config, &app.id, &build_id)
            .await
            .expect("unpin deletes the ref");
        unpin_input(&h.state.pool, &h.state.config, &app.id, &build_id)
            .await
            .expect("a second unpin converges");
    }

    /// Blocking git for tests: the runner's `run_cmd` is async (it reaps
    /// process groups), so shell out directly with a fixed identity — but
    /// off the runtime workers, like every other test git helper: the stub
    /// S3 and the node under test live on this test's runtime, and a
    /// blocked worker stalls their bucket reads mid-push.
    async fn blocking_git(dir: &std::path::Path, args: &[&str]) -> String {
        let dir = dir.to_path_buf();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        tokio::task::spawn_blocking(move || {
            let out = std::process::Command::new("git")
                .args(&args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        })
        .await
        .expect("git task")
    }

    /// The boot sweep removes only bare per-run deploy worktree names: a
    /// digits-only dir goes (with tenant-shaped content inside), while a
    /// build-check dir, a non-digits dir, a symlink and anything outside
    /// `builds/` survive untouched.
    #[tokio::test]
    #[cfg(unix)]
    async fn boot_sweep_removes_only_digit_worktrees() {
        let root = crate::testutil::TempDir::new("noite-boot-sweep");
        let builds = root.path().join("builds");
        let slug = builds.join("app");
        // A leftover deploy worktree: digits-only, holding tenant content
        // plus a decoy trash name.
        let stale = slug.join("1766000000000");
        let mut deep = stale.clone();
        for _ in 0..50 {
            deep = deep.join("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("big"), vec![0u8; 1024]).unwrap();
        std::fs::write(stale.join(".noite-trash-1"), "decoy").unwrap();
        // A build-check dir: same tree, `-build-check` suffix plus marker.
        let check = slug.join("1766000000000-build-check");
        std::fs::create_dir_all(&check).unwrap();
        std::fs::write(check.join(WORK_MARKER), b"build-check\n").unwrap();
        // An unrelated dir, a symlink to outside, and app data beside
        // `builds/` (never candidates).
        std::fs::create_dir_all(slug.join("keep-me")).unwrap();
        std::fs::write(slug.join("keep-me").join("f"), "x").unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "platform").unwrap();
        std::os::unix::fs::symlink(&outside, slug.join("999")).unwrap();
        let cache = root.path().join("cache").join("app");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("data"), "cached").unwrap();

        sweep_leftover_deploy_worktrees_under(&builds).await;

        assert!(!stale.exists(), "the leftover deploy worktree goes");
        assert!(check.join(WORK_MARKER).is_file(), "build-check dirs stay");
        assert!(
            slug.join("keep-me").join("f").is_file(),
            "unrelated dirs stay"
        );
        assert!(
            slug.join("999").is_symlink(),
            "symlinks never match, and are never followed"
        );
        assert_eq!(
            std::fs::read(outside.join("keep")).unwrap(),
            b"platform",
            "the link target is untouched"
        );
        assert!(
            cache.join("data").is_file(),
            "app data beside builds/ stays"
        );
        // The sweep removed the only deep tree, so the shallow remainder
        // is safe for the TempDir drop.
    }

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

    /// A passing script keeps the success the build earned: the receipt is
    /// `success`/`passed`, the script's output joins the log under the step
    /// caps, and the stage measurement covers build plus script.
    #[tokio::test]
    async fn check_script_passed_keeps_success() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-pass").await;
        let work = h.dir.join("script-pass");
        let src = work.join("src");
        write_tree(
            &src,
            Some(r#"{"scripts": {"verify": "node -e \"console.log('SCRIPT-PASS-OUT')\""}}"#),
            &[("wrangler.json", r#"{"name": "t"}"#)],
        );
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        run_build(&h.state.pool, &h.state.config, &app, &row, &work, src)
            .await
            .expect("passing script keeps success");
        let (status, name, script, ms, log) = row_state(&h, &row.id).await;
        assert_eq!(status, "running");
        assert_eq!(name.as_deref(), Some("verify"));
        assert_eq!(script.as_deref(), Some(SCRIPT_PASSED));
        assert!(ms.is_some(), "script time counts as build time");
        assert!(log.contains("▸ script: bun run verify"), "{log}");
        assert!(log.contains("SCRIPT-PASS-OUT"), "{log}");
    }

    /// A failing script fails the check with it: the error summary is exactly
    /// `<name> failed`, and the script's own output is preserved for the
    /// terminal close.
    #[tokio::test]
    async fn check_script_failed_fails_the_build() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-fail").await;
        let work = h.dir.join("script-fail");
        let src = work.join("src");
        write_tree(
            &src,
            Some(
                r#"{"scripts": {"verify": "node -e \"console.log('SCRIPT-FAIL-OUT');process.exit(1)\""}}"#,
            ),
            &[("wrangler.json", r#"{"name": "t"}"#)],
        );
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        let err = run_build(&h.state.pool, &h.state.config, &app, &row, &work, src)
            .await
            .expect_err("failing script fails the build");
        let detail = format!("{err:#}");
        assert!(
            detail.starts_with("verify failed\n"),
            "the summary is exactly `<name> failed`: {detail}"
        );
        assert!(detail.contains("SCRIPT-FAIL-OUT"), "{detail}");
        let (_, _, script, ms, _) = row_state(&h, &row.id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_FAILED));
        assert!(ms.is_some(), "script time counts as build time");
    }

    /// A chatty failing script keeps the exact summary: the carried output
    /// is bounded, so the `<name> failed` head survives the worker's detail
    /// tail, and the output's end still closes the log.
    #[tokio::test]
    async fn check_script_failed_chatty_keeps_summary() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-chatty").await;
        let work = h.dir.join("script-chatty");
        let src = work.join("src");
        write_tree(
            &src,
            Some(
                r#"{"scripts": {"verify": "node -e \"console.log('X'.repeat(100000));console.log('CHATTY-END');process.exit(1)\""}}"#,
            ),
            &[("wrangler.json", r#"{"name": "t"}"#)],
        );
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        let err = run_build(&h.state.pool, &h.state.config, &app, &row, &work, src)
            .await
            .expect_err("a failing script fails the build");
        let detail = format!("{err:#}");
        assert!(
            detail.starts_with("verify failed\n"),
            "the summary stays exact past the detail caps"
        );
        assert!(
            detail.len() < 24 * 1024,
            "the whole detail survives the worker's 24 KiB tail"
        );
        assert!(detail.contains("CHATTY-END"), "{detail}");
    }

    /// A name no manifest carries is `missing`, never a failure: the build
    /// alone decides, with a log line saying why. Needs no executor — a
    /// tree with no `package.json` installs nothing — so it runs everywhere.
    #[tokio::test]
    async fn check_script_missing_keeps_success() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-missing").await;
        let work = h.dir.join("script-missing");
        let src = work.join("src");
        write_tree(&src, None, &[("wrangler.json", r#"{"name": "t"}"#)]);
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        run_build(&h.state.pool, &h.state.config, &app, &row, &work, src)
            .await
            .expect("missing script keeps success");
        let (_, _, script, _, log) = row_state(&h, &row.id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_MISSING));
        assert!(log.contains("no package.json"), "{log}");
        assert!(log.contains("verify"), "{log}");
    }

    /// Omitting the script runs nothing at all: the same success path as
    /// before scripts existed, with no script columns touched. Needs no
    /// executor, so it runs everywhere.
    #[tokio::test]
    async fn omitted_script_runs_nothing() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-omitted").await;
        let work = h.dir.join("script-omitted");
        let src = work.join("src");
        write_tree(&src, None, &[("wrangler.json", r#"{"name": "t"}"#)]);
        let row = insert_running_row(&h, &app, &crate::models::new_id(), None).await;
        run_build(&h.state.pool, &h.state.config, &app, &row, &work, src)
            .await
            .expect("omitted script succeeds like before");
        let (_, name, script, _, log) = row_state(&h, &row.id).await;
        assert_eq!(name, None);
        assert_eq!(script, None);
        assert!(!log.contains("▸ script:"), "{log}");
    }

    /// A script that deletes `dist/` cannot change what the receipt says
    /// about the build: the pinned source no longer verifies over the
    /// validated root, so the check fails with the script.
    #[tokio::test]
    async fn check_script_deleting_dist_fails() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-rm").await;
        let work = h.dir.join("script-rm");
        let src = work.join("src");
        write_tree(
            &src,
            Some(
                r#"{"scripts": {"verify": "node -e \"require('fs').rmSync('dist',{recursive:true,force:true})\""}}"#,
            ),
            &[("dist/wrangler.json", r#"{"name": "t"}"#)],
        );
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        let err = run_build(
            &h.state.pool,
            &h.state.config,
            &app,
            &row,
            &work,
            src.clone(),
        )
        .await
        .expect_err("a script that deletes dist/ fails the check");
        let detail = format!("{err:#}");
        assert!(detail.starts_with("verify failed\n"), "{detail}");
        assert!(
            !src.join("dist").exists(),
            "the script really deleted dist/"
        );
        let (_, _, script, ms, _) = row_state(&h, &row.id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_FAILED));
        assert!(ms.is_some(), "the time persists on the root-broken path");
    }

    /// A script cannot rescue a failed build: when the build stage (or the
    /// pre-script deploy-root validation) fails, the script never runs —
    /// still `pending` — and its rescue never lands on disk.
    #[tokio::test]
    async fn failed_build_never_runs_its_script() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-rescue").await;
        let work = h.dir.join("script-rescue");
        let src = work.join("src");
        write_tree(
            &src,
            Some(
                r#"{"scripts": {"verify": "node -e \"require('fs').mkdirSync('dist',{recursive:true});require('fs').writeFileSync('dist/wrangler.json','{}')\""}}"#,
            ),
            &[],
        );
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        let err = run_build(
            &h.state.pool,
            &h.state.config,
            &app,
            &row,
            &work,
            src.clone(),
        )
        .await
        .expect_err("a rootless tree fails before any script");
        assert!(format!("{err:#}").contains("nothing to deploy"), "{err:#}");
        assert!(!src.join("dist").exists(), "the rescue script never ran");
        let (_, _, script, ms, log) = row_state(&h, &row.id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_PENDING));
        assert!(ms.is_some(), "the build's own time persists on failure");
        assert!(!log.contains("▸ script:"), "{log}");
    }

    /// A build that plants a FIFO lockfile cannot hang the worker: the
    /// manifest read and the manager detection both go through the
    /// runner's capped regular-file reads, so the post-tenant FIFO is
    /// never opened. The body runs on a thread of its own with an outer
    /// std timeout: on a regression the blocking open parks that thread
    /// while this one fails the test instead of hanging the suite.
    #[tokio::test]
    async fn build_planted_fifo_lockfile_cannot_hang_the_worker() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-fifo").await;
        let work = h.dir.join("script-fifo");
        let src = work.join("src");
        write_tree(
            &src,
            Some(r#"{"scripts": {"build": "mkfifo pnpm-lock.yaml", "verify": "echo FIFO-OK"}}"#),
            &[("wrangler.json", r#"{"name": "t"}"#)],
        );
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        let id = row.id.clone();
        let pool = h.state.pool.clone();
        let config = h.state.config.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime");
            tx.send(rt.block_on(run_build(&pool, &config, &app, &row, &work, src)))
                .ok();
        });
        rx.recv_timeout(Duration::from_secs(60))
            .expect("a planted FIFO must not hang the worker")
            .expect("the script runs from the guarded reads");
        let (_, _, script, _, log) = row_state(&h, &id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_PASSED));
        assert!(log.contains("FIFO-OK"), "{log}");
    }

    /// A build that swaps `package.json` for a symlink to `/dev/zero`
    /// fails the read instead of hanging or exhausting the worker: the
    /// manifest read refuses links, so the check fails closed with the
    /// script still `pending`. Without the guarded read this never ends.
    #[tokio::test]
    async fn build_swapped_manifest_symlink_fails_closed() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-devzero").await;
        let work = h.dir.join("script-devzero");
        let src = work.join("src");
        write_tree(
            &src,
            Some(
                r#"{"scripts": {"build": "ln -sf /dev/zero package.json", "verify": "echo SYMLINK-OK"}}"#,
            ),
            &[("wrangler.json", r#"{"name": "t"}"#)],
        );
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(60),
            run_build(&h.state.pool, &h.state.config, &app, &row, &work, src),
        )
        .await
        .expect("a swapped manifest symlink must not hang the worker");
        let err = outcome.expect_err("a refused manifest read fails the check");
        assert!(!format!("{err:#}").starts_with("verify failed"), "{err:#}");
        let (_, _, script, ms, _) = row_state(&h, &row.id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_PENDING));
        assert!(ms.is_some(), "the build's own time persists");
    }

    /// A build that replaces `package.json` with a huge invalid manifest
    /// fails the capped read instead of parsing unbounded bytes: the
    /// check fails closed with the script still `pending`.
    #[tokio::test]
    async fn build_replaced_manifest_fails_closed() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-huge").await;
        let work = h.dir.join("script-huge");
        let src = work.join("src");
        write_tree(
            &src,
            Some(
                r#"{"scripts": {"build": "node -e \"require('fs').writeFileSync('package.json','x'.repeat(8*1024*1024))\"", "verify": "echo HUGE-OK"}}"#,
            ),
            &[("wrangler.json", r#"{"name": "t"}"#)],
        );
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        let err = run_build(&h.state.pool, &h.state.config, &app, &row, &work, src)
            .await
            .expect_err("an oversized manifest fails the check");
        assert!(!format!("{err:#}").starts_with("verify failed"), "{err:#}");
        let (_, _, script, _, _) = row_state(&h, &row.id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_PENDING));
    }

    /// A script that exits 0 but blows the work quota still fails the check
    /// with it: `failed`, never `pending` — and the time is still metered.
    #[tokio::test]
    async fn script_blowing_the_work_quota_fails() {
        require_sandbox_manager!();
        let h = Harness::with_config(|cfg| cfg.build_max_mb = 1).await;
        let app = h.seed_app("builds-script-quota").await;
        let work = h.dir.join("script-quota");
        let src = work.join("src");
        write_tree(
            &src,
            Some(
                r#"{"scripts": {"verify": "node -e \"require('fs').writeFileSync('big.bin',Buffer.alloc(3*1024*1024))\""}}"#,
            ),
            &[("wrangler.json", r#"{"name": "t"}"#)],
        );
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        let err = run_build(&h.state.pool, &h.state.config, &app, &row, &work, src)
            .await
            .expect_err("a script blowing the quota fails the check");
        let detail = format!("{err:#}");
        assert!(detail.starts_with("verify failed\n"), "{detail}");
        assert!(detail.contains("exceeds"), "{detail}");
        let (_, _, script, ms, _) = row_state(&h, &row.id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_FAILED));
        assert!(ms.is_some(), "the time is metered on the quota path too");
    }

    /// A script that replaces the worktree with a symlink cannot move the
    /// containment fence: the pinned source no longer verifies, so the
    /// check fails with the script — never `success`.
    #[tokio::test]
    async fn script_replacing_the_worktree_is_refused() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-symlink").await;
        let work = h.dir.join("script-symlink");
        let src = work.join("src");
        write_tree(
            &src,
            Some(
                r#"{"scripts": {"verify": "node -e \"process.chdir('..');require('fs').renameSync('src','src-real');require('fs').symlinkSync('/tmp','src')\""}}"#,
            ),
            &[("wrangler.json", r#"{"name": "t"}"#)],
        );
        let row = insert_running_row(&h, &app, &crate::models::new_id(), Some("verify")).await;
        let err = run_build(&h.state.pool, &h.state.config, &app, &row, &work, src)
            .await
            .expect_err("a worktree symlink escape is refused");
        let detail = format!("{err:#}");
        assert!(detail.starts_with("verify failed\n"), "{detail}");
        assert!(detail.contains("changed under the build"), "{detail}");
        let (_, _, script, ms, _) = row_state(&h, &row.id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_FAILED));
        assert!(ms.is_some(), "the build's own time persists");
    }

    /// The script-status writer reports `Applied` on a running row and
    /// `Refused` once the row is terminal: an abandoned attempt keeps
    /// `pending`, never a late outcome. Needs no executor.
    #[tokio::test]
    async fn script_status_writer_reports_applied_and_refused() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-script-status").await;
        let id = crate::models::new_id();
        insert_running_row(&h, &app, &id, Some("verify")).await;
        assert!(
            set_script_status(&h.state.pool, &id, SCRIPT_PASSED)
                .await
                .expect("status write"),
            "a running row applies"
        );
        close(&h.state.pool, &id, SUCCESS, None, "ok", false)
            .await
            .expect("close");
        assert!(
            !set_script_status(&h.state.pool, &id, SCRIPT_FAILED)
                .await
                .expect("status write"),
            "a terminal row refuses"
        );
        let (_, _, script, _, _) = row_state(&h, &id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_PASSED));
    }

    /// Deploys never run check scripts: the deploy's own build stage ignores
    /// a failing `verify` and still stages the root.
    #[tokio::test]
    async fn deploy_stage_ignores_check_scripts() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let app = h.seed_app("builds-deploy-ignores").await;
        let work = h.dir.join("deploy-ignores");
        let src = work.join("src");
        write_tree(
            &src,
            Some(r#"{"scripts": {"verify": "node -e \"process.exit(1)\""}}"#),
            &[("wrangler.json", r#"{"name": "t"}"#)],
        );
        let id = crate::models::new_id();
        insert_running_row(&h, &app, &id, Some("verify")).await;
        let mut log = RowLog {
            pool: &h.state.pool,
            id: id.clone(),
        };
        let mut stage_ms = None;
        deploy::run_build_stage(
            &h.state.pool,
            &h.state.config,
            &app,
            &DeployTarget::Production,
            &work,
            &src,
            &mut log,
            &mut stage_ms,
        )
        .await
        .expect("the deploy stage ignores check scripts");
        let (_, _, script, _, log) = row_state(&h, &id).await;
        assert_eq!(script.as_deref(), Some(SCRIPT_PENDING));
        assert!(!log.contains("▸ script:"), "{log}");
    }

    /// A tree committed on `refs/drafts/d1` through the same publish path a
    /// server-side commit uses, so the worker's fetch finds its sha on the
    /// fake node.
    async fn seed_draft_tree(h: &Harness, slug: &str, files: &[(&str, &str)]) -> (App, String) {
        let app = h.seed_app(slug).await;
        let work = h.dir.join(format!("work-{slug}"));
        std::fs::create_dir_all(&work).expect("worktree");
        write_tree(&work, Some(r#"{"scripts": {"verify": "true"}}"#), files);
        blocking_git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
        blocking_git(&work, &["add", "-A"]).await;
        blocking_git(&work, &["commit", "-qm", "seed"]).await;
        let sha = blocking_git(&work, &["rev-parse", "HEAD"]).await;
        let bare = crate::git::forge::read_mirror(&h.state, &app.slug)
            .await
            .expect("mirror");
        blocking_git(
            &bare,
            &[
                "fetch",
                "--quiet",
                work.to_str().expect("work path"),
                "+refs/heads/main:refs/heads/main",
            ],
        )
        .await;
        crate::git::forge::publish_refname(&h.state, &app, "refs/drafts/d1", None, Some(&sha))
            .await
            .expect("publish draft");
        // The worker runs the tree's own `verify`, not the seed's.
        std::fs::remove_file(work.join("package.json")).ok();
        (app, sha)
    }

    /// Queue one build exactly as admission leaves it: the worker (not the
    /// test) owns everything after.
    async fn queue_script_build(h: &Harness, app: &App, sha: &str, script: &str) -> String {
        let id = crate::models::new_id();
        let now = now_iso();
        sqlx::query(
            "INSERT INTO project_build \
             (id, project_id, source_ref, sha, input_key, status, log, log_truncated, \
              created_at, updated_at, script_name, script_status) \
             VALUES (?, ?, 'refs/drafts/d1', ?, ?, 'queued', '▸ queued\n', 0, ?, ?, ?, 'pending')",
        )
        .bind(&id)
        .bind(&app.id)
        .bind(sha)
        .bind(pin_ref(&id))
        .bind(&now)
        .bind(&now)
        .bind(script)
        .execute(&h.state.pool)
        .await
        .expect("queued row");
        id
    }

    /// End to end through the worker: admission's queued row becomes a
    /// `success` receipt with the script `passed`, and the script's output
    /// joins the log.
    #[tokio::test]
    async fn worker_runs_requested_script_to_success() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let (app, sha) = seed_draft_tree(
            &h,
            "builds-worker-pass",
            &[
                (
                    "package.json",
                    r#"{"scripts": {"verify": "node -e \"console.log('WORKER-PASS-OUT')\""}}"#,
                ),
                ("wrangler.json", r#"{"name": "t"}"#),
            ],
        )
        .await;
        let id = queue_script_build(&h, &app, &sha, "verify").await;
        let gate = crate::deploy::HeavyGate::new(1);
        drive_one(&h.state.pool, &h.state.config, &h.state.deploying, &gate)
            .await
            .expect("drive one build");
        let (status, name, script, _, log): (
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            String,
        ) = row_state(&h, &id).await;
        assert_eq!(status, SUCCESS);
        assert_eq!(name.as_deref(), Some("verify"));
        assert_eq!(script.as_deref(), Some(SCRIPT_PASSED));
        assert!(log.contains("WORKER-PASS-OUT"), "{log}");
    }

    /// End to end through the worker: a failing script fails the build with
    /// it — the receipt is `failed`, the error is exactly `<name> failed`,
    /// and the script's own output closes the log.
    #[tokio::test]
    async fn worker_failing_script_fails_the_build() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let (app, sha) = seed_draft_tree(
            &h,
            "builds-worker-fail",
            &[
                (
                    "package.json",
                    r#"{"scripts": {"verify": "node -e \"console.log('WORKER-FAIL-OUT');process.exit(1)\""}}"#,
                ),
                ("wrangler.json", r#"{"name": "t"}"#),
            ],
        )
        .await;
        let id = queue_script_build(&h, &app, &sha, "verify").await;
        let gate = crate::deploy::HeavyGate::new(1);
        drive_one(&h.state.pool, &h.state.config, &h.state.deploying, &gate)
            .await
            .expect("drive one build");
        let (status, _, script, _, log): (
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            String,
        ) = row_state(&h, &id).await;
        let (error,): (Option<String>,) =
            sqlx::query_as("SELECT error FROM project_build WHERE id = ?")
                .bind(&id)
                .fetch_one(&h.state.pool)
                .await
                .expect("error");
        assert_eq!(status, FAILED);
        assert_eq!(error.as_deref(), Some("verify failed"));
        assert_eq!(script.as_deref(), Some(SCRIPT_FAILED));
        // The failing script's own output closes the log: after the
        // `ERROR: verify failed` line, never before it (where the bounded
        // tail could truncate it away).
        let error_at = log
            .find("ERROR: verify failed")
            .unwrap_or_else(|| panic!("no error line: {log}"));
        let out_at = log
            .find("WORKER-FAIL-OUT")
            .unwrap_or_else(|| panic!("no script output: {log}"));
        assert!(error_at < out_at, "{log}");
    }

    /// A run cut during its script (lifetime timeout, operator stop,
    /// restart) never resolves the script: the receipt is `stale` with the
    /// script still `pending`. Proved by driving the worker until the
    /// script starts, aborting the run mid-script, and running the boot
    /// recovery that owns abandoned rows.
    #[tokio::test]
    async fn cut_during_script_leaves_stale_with_pending_script() {
        require_sandbox_manager!();
        let h = Harness::new().await;
        let (app, sha) = seed_draft_tree(
            &h,
            "builds-worker-cut",
            &[
                (
                    "package.json",
                    r#"{"scripts": {"verify": "node -e \"setInterval(()=>{},1000)\""}}"#,
                ),
                ("wrangler.json", r#"{"name": "t"}"#),
            ],
        )
        .await;
        let id = queue_script_build(&h, &app, &sha, "verify").await;
        let gate = crate::deploy::HeavyGate::new(1);
        let pool = h.state.pool.clone();
        let config = h.state.config.clone();
        let deploying = h.state.deploying.clone();
        let drive = tokio::spawn(async move {
            drive_one(&pool, &config, &deploying, &gate)
                .await
                .expect("drive one build")
        });
        // Wait for the script to start: the log line proves the run is
        // inside the script, not merely queued behind it. No sleeps — poll
        // the row and yield, with a deadline that fails loudly instead of
        // wedging the suite.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let (_, _, _, _, log) = row_state(&h, &id).await;
            if log.contains("▸ script:") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the script never started: {log}"
            );
            tokio::task::yield_now().await;
        }
        drive.abort();
        let _ = drive.await;
        recover_running(&h.state.pool).await;
        let (status, name, script, _, log) = row_state(&h, &id).await;
        assert!(log.contains("▸ script:"), "cut landed mid-script: {log}");
        assert_eq!(status, STALE);
        assert_eq!(name.as_deref(), Some("verify"));
        assert_eq!(script.as_deref(), Some(SCRIPT_PENDING));
    }

    /// Step output that already dropped head bytes marks the row truncated
    /// even when the kept tail is short: the flag records the drop, not the
    /// length.
    #[tokio::test]
    async fn truncated_step_output_marks_the_row() {
        let h = Harness::new().await;
        let app = h.seed_app("builds-truncated-flag").await;
        let id = crate::models::new_id();
        insert_running_row(&h, &app, &id, None).await;
        let mut log = RowLog {
            pool: &h.state.pool,
            id: id.clone(),
        };
        log.output("short", true)
            .await
            .expect("flagged output appends");
        let (log,): (String,) = sqlx::query_as("SELECT log FROM project_build WHERE id = ?")
            .bind(&id)
            .fetch_one(&h.state.pool)
            .await
            .expect("log");
        let (flag,): (i64,) =
            sqlx::query_as("SELECT log_truncated FROM project_build WHERE id = ?")
                .bind(&id)
                .fetch_one(&h.state.pool)
                .await
                .expect("flag");
        assert_eq!(log, "short\n");
        assert_eq!(flag, 1, "the drop is recorded");
    }
}
