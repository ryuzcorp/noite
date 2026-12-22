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
    // also accept. The base is the verified pin, never a fresh resolution.
    let src_root = staged.src.verify()?;
    let root = deploy::contained_deploy_root(&src_root, &staged.deploy_root)?;
    log.log(&format!("✓ build: {}\n", root.display())).await?;
    Ok(())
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
    use crate::api::tests::Harness;
    use crate::transfer::fakenode::FakeNode;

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
}
