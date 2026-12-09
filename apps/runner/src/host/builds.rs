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

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;

use crate::config::Config;
use crate::host::deploy::{self, BuildLog, DeployTarget};
use crate::host::{exec, git_http, s3, source};
use crate::models::{new_id, now_iso, App};

/// `project_build.status` vocabulary. `stale` is terminal and means the run
/// was interrupted (restart, lifetime cut) or its pinned input is gone: the
/// outcome is unknown, never a substituted build.
pub const SUCCESS: &str = "success";
pub const FAILED: &str = "failed";
pub const STALE: &str = "stale";

/// Terminal statuses: the receipt set `GET /v2/usage` reads as `build_ms`.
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

/// Append one log line to a running row, keeping the bounded tail. `false`
/// when the row is no longer running (another writer closed it) — the run
/// must stop rather than keep working for a receipt that already closed.
pub async fn append_log(pool: &SqlitePool, id: &str, text: &str) -> sqlx::Result<bool> {
    let Some((log, truncated)): Option<(String, i64)> =
        sqlx::query_as("SELECT log, log_truncated FROM project_build WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(false);
    };
    let combined = format!("{log}{text}");
    let over = combined.len() > LOG_CAP_BYTES;
    let tail = crate::lifecycle::tail_utf8(&combined, LOG_CAP_BYTES).to_string();
    let done = sqlx::query(
        "UPDATE project_build SET log = ?, log_truncated = ?, updated_at = ? \
         WHERE id = ? AND status = 'running'",
    )
    .bind(&tail)
    .bind(if over { 1 } else { truncated })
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
    let Some((log, truncated)): Option<(String, i64)> =
        sqlx::query_as("SELECT log, log_truncated FROM project_build WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(false);
    };
    let combined = format!("{log}{text}");
    let over = combined.len() > LOG_CAP_BYTES;
    let tail = crate::lifecycle::tail_utf8(&combined, LOG_CAP_BYTES).to_string();
    let now = now_iso();
    let done = sqlx::query(
        "UPDATE project_build SET status = ?, error = ?, log = ?, log_truncated = ?, \
         finished_at = ?, updated_at = ? \
         WHERE id = ? AND status IN ('queued','running')",
    )
    .bind(status)
    .bind(error)
    .bind(&tail)
    .bind(if over { 1 } else { truncated })
    .bind(&now)
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// The oldest queued rows this tick may consider (a busy app's row must not
/// starve another project's build).
async fn queued_ids(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT id FROM project_build WHERE status = 'queued' ORDER BY created_at ASC LIMIT 8",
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
        if let Err(e) = tick(&pool, &cfg, &deploying).await {
            tracing::warn!(error = %format!("{e:#}"), "build worker tick failed");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// One tick: sweep, then drive at most one queued build (the heavy gate
/// serializes builds anyway; claiming one keeps the loop honest).
async fn tick(
    pool: &SqlitePool,
    cfg: &Config,
    deploying: &deploy::Deploying,
) -> anyhow::Result<()> {
    sweep(pool, cfg).await;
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
    let build = tokio::time::timeout(lifetime, run_build(pool, cfg, &app, &row, &work.path)).await;
    match build {
        Ok(Ok((_staged, _src))) => {
            let text = "✓ build ok: the tree produces a deployable root\n";
            let _ = close(pool, &row.id, SUCCESS, None, text).await;
        }
        Ok(Err(e)) => {
            let detail = crate::lifecycle::strip_ansi(&format!("{e:#}")).into_owned();
            let detail = crate::lifecycle::tail_utf8(detail.trim_end(), 24 * 1024).to_string();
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
    let _ = tokio::fs::remove_dir_all(&work.path).await;
    exec::prune_build_cache(&exec::build_cache_dir(cfg, &app.slug), cfg.build_cache_mb);
    // The pinned input has served its purpose; the sweep retries if this
    // delete fails.
    if let Err(e) = s3::s3_delete_key(cfg, &row.input_key).await {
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
) -> anyhow::Result<(deploy::BuildStage, PathBuf)> {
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
    let src = fetch_pinned(cfg, work, &row.input_key, &row.sha).await?;
    let staged = deploy::run_build_stage(
        pool,
        cfg,
        app,
        &DeployTarget::Production,
        work,
        &src,
        &mut log,
    )
    .await?;
    // A check must prove the root is safe to deploy later, not just that the
    // build exited 0: the same containment rule the deploy applies to the
    // canonical root (a `dist` symlink out of the worktree would ship
    // platform files).
    let root = staged.deploy_root.canonicalize()?;
    let src_root = src.canonicalize()?;
    if !root.starts_with(&src_root) {
        anyhow::bail!(
            "deploy root {} resolves outside the worktree",
            staged.deploy_root.display()
        );
    }
    log.log(&format!("✓ build: {}\n", root.display())).await?;
    Ok((staged, src))
}

/// Download the per-build input bundle and check out exactly its pinned sha.
/// There is deliberately no fallback to a live ref or mirror: the input is
/// the pin, and a missing/undecodable one fails the build instead of
/// building different bytes.
async fn fetch_pinned(cfg: &Config, work: &Path, key: &str, sha: &str) -> anyhow::Result<PathBuf> {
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
    s3::s3_cp_download(cfg, &cfg.s3_uri(key), &bundle)
        .await
        .map_err(|e| anyhow::anyhow!("pinned build input {key} is unavailable: {e:#}"))?;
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
    .map_err(|e| anyhow::anyhow!("pinned build input does not contain {sha}: {e:#}"))?;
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
    let tmp = std::env::temp_dir().join(format!("noite-build-input-{}", new_id()));
    let tmp_arg = tmp
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("temporary path is not UTF-8"))?
        .to_string();
    let bundled = exec::run_cmd(
        "git",
        &[&git_dir, "bundle", "create", &tmp_arg, sha],
        None,
        &[],
        Duration::from_secs(120),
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
        let out = crate::lifecycle::strip_ansi(out);
        let tail = crate::lifecycle::tail_utf8(out.trim_end(), STEP_OUTPUT_TAIL);
        if tail.is_empty() {
            return Ok(());
        }
        self.log(&format!("{tail}\n")).await
    }
}
