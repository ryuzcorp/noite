//! Standalone workflow runs (stack spec §8.1): one immutable attempt per
//! `(project_id, sha, trigger)` queued against the repo's `noite.ci.yaml`
//! at that exact SHA.
//!
//! ```mermaid
//! stateDiagram-v2
//!   [*] --> Queued: queue_run
//!   Queued --> Running: claim_next_queued (single worker)
//!   Queued --> Cancelled: cancel
//!   Running --> Passed: all jobs green
//!   Running --> Failed: job failed / timeout / missing workflow
//!   Running --> Cancelled: cancel (checked before the verdict lands)
//! ```
//!
//! Every transition runs through [`transition`], which reports `Applied` or
//! `Refused` and never rewrites a terminal row. A rerun queues a fresh row
//! with the same immutable inputs — history is append-only. Green jobs
//! record required-check passes under their own names for the run's exact
//! SHA ([`crate::workflows::checks`]); red runs record nothing, so a failed
//! check keeps blocking promotion until a green run at a new SHA lands.
//!
//! Execution claims the runner's shared heavy-job gate at preview priority
//! (SPEC §9.2: production preempts previews; preview/local CI shares the
//! preview lane) and runs the same [`ryuz_workflow`] engine as the deploy
//! lane, minus the deploy: no `dist/` is required, no tenant secrets are
//! passed (preview/local CI never gets production secrets), and nothing is
//! staged or activated. The tree materializes from the warm bare mirror
//! (`repos/<slug>.git`) at the run's pinned SHA — a missing object fails
//! the run explicitly instead of running an older SHA.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Longest run log kept on the row, in bytes (tail-kept).
pub const MAX_RUN_LOG_BYTES: usize = 262_144;

/// Closed lifecycle of one workflow run. Wire/DB strings are fixed; the
/// only transition point is [`transition`], and [`can_transition`] is the
/// table every test pins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowStatus {
    Queued,
    Running,
    Passed,
    Failed,
    Cancelled,
}

impl WorkflowStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "passed" => Some(Self::Passed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Passed | Self::Failed | Self::Cancelled)
    }
}

/// The transition table: rows are current states, columns are targets.
pub fn can_transition(from: WorkflowStatus, to: WorkflowStatus) -> bool {
    matches!(
        (from, to),
        (WorkflowStatus::Queued, WorkflowStatus::Running)
            | (WorkflowStatus::Queued, WorkflowStatus::Cancelled)
            | (WorkflowStatus::Running, WorkflowStatus::Passed)
            | (WorkflowStatus::Running, WorkflowStatus::Failed)
            | (WorkflowStatus::Running, WorkflowStatus::Cancelled)
    )
}

/// What [`transition`] decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    Applied,
    RefusedState { current: WorkflowStatus },
    RefusedMissing,
}

impl TransitionOutcome {
    pub fn is_applied(self) -> bool {
        matches!(self, Self::Applied)
    }
}

/// One queued/running claim the worker owns.
#[derive(Debug, Clone)]
pub struct RunClaim {
    pub run_id: String,
    pub project_id: String,
    pub sha: String,
    pub trigger: String,
    pub pr_number: Option<i64>,
    pub commit_sha: String,
}

/// One stored run row.
#[derive(Debug, Clone)]
pub struct WorkflowRun {
    pub id: String,
    pub project_id: String,
    pub sha: String,
    pub trigger: String,
    pub pr_number: Option<i64>,
    pub commit_sha: String,
    pub workflow_name: Option<String>,
    pub jobs: Vec<String>,
    pub status: WorkflowStatus,
    pub conclusion: Option<String>,
    pub log: String,
    pub created_at: String,
    pub updated_at: String,
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Queue one run: validate the SHA and trigger, parse the repo workflow
/// later at execution (the tree at this SHA is the authority, never the
/// request body). Returns the fresh run id.
pub async fn queue_run(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    sha: &str,
    trigger: WorkflowTrigger,
    pr_number: Option<i64>,
) -> Result<String, String> {
    let sha = sha.trim().to_lowercase();
    if !valid_sha(&sha) {
        return Err("sha must be a 40-char lowercase hex commit SHA".to_string());
    }
    if trigger == WorkflowTrigger::PullRequest && pr_number.is_none() {
        return Err("pull_request runs need a PR number".to_string());
    }
    let id = crate::models::new_id();
    let now = crate::models::now_iso();
    sqlx::query(
        "INSERT INTO workflow_run (id, project_id, sha, trigger, pr_number, commit_sha, status, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, 'queued', ?, ?)",
    )
    .bind(&id)
    .bind(project_id)
    .bind(&sha)
    .bind(trigger.as_str())
    .bind(pr_number)
    .bind(&sha)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(id)
}

/// What triggered the run. Re-exported at the module root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowTrigger {
    Push,
    LocalBranch,
    Manual,
    PullRequest,
}

impl WorkflowTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::LocalBranch => "local",
            Self::Manual => "manual",
            Self::PullRequest => "pull_request",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "push" => Some(Self::Push),
            "local" => Some(Self::LocalBranch),
            "manual" => Some(Self::Manual),
            "pull_request" => Some(Self::PullRequest),
            _ => None,
        }
    }
}

/// Atomically transition one run row. Terminal rows are never rewritten; a
/// transition outside [`can_transition`] is refused with the current state.
pub async fn transition(
    pool: &sqlx::SqlitePool,
    run_id: &str,
    to: WorkflowStatus,
) -> Result<TransitionOutcome, String> {
    let row: Option<(String,)> = sqlx::query_as("SELECT status FROM workflow_run WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("db: {e}"))?;
    let Some((current_raw,)) = row else {
        return Ok(TransitionOutcome::RefusedMissing);
    };
    let current = WorkflowStatus::parse(&current_raw)
        .ok_or_else(|| format!("unknown status {current_raw:?}"))?;
    if !can_transition(current, to) {
        return Ok(TransitionOutcome::RefusedState { current });
    }
    let now = crate::models::now_iso();
    let conclusion: Option<&str> = match to {
        WorkflowStatus::Passed => Some("passed"),
        WorkflowStatus::Failed => Some("failed"),
        WorkflowStatus::Cancelled => Some("cancelled"),
        WorkflowStatus::Queued | WorkflowStatus::Running => None,
    };
    let updated = sqlx::query(
        "UPDATE workflow_run SET status = ?, conclusion = COALESCE(?, conclusion), updated_at = ? \
         WHERE id = ? AND status = ?",
    )
    .bind(to.as_str())
    .bind(conclusion)
    .bind(&now)
    .bind(run_id)
    .bind(current_raw)
    .execute(pool)
    .await
    .map_err(|e| format!("db: {e}"))?
    .rows_affected();
    if updated == 1 {
        Ok(TransitionOutcome::Applied)
    } else {
        // Lost a race with a concurrent writer: re-read the truth.
        let row: Option<(String,)> = sqlx::query_as("SELECT status FROM workflow_run WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("db: {e}"))?;
        match row.and_then(|(raw,)| WorkflowStatus::parse(&raw)) {
            Some(current) => Ok(TransitionOutcome::RefusedState { current }),
            None => Ok(TransitionOutcome::RefusedMissing),
        }
    }
}

/// Claim the oldest queued run (single worker owns it after this returns).
pub async fn claim_next_queued(pool: &sqlx::SqlitePool) -> Result<Option<RunClaim>, String> {
    let row: Option<(String, String, String, String, Option<i64>, String)> = sqlx::query_as(
        "SELECT id, project_id, sha, trigger, pr_number, commit_sha FROM workflow_run \
         WHERE status = 'queued' ORDER BY created_at ASC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let Some((id, project_id, sha, trigger, pr_number, commit_sha)) = row else {
        return Ok(None);
    };
    match transition(pool, &id, WorkflowStatus::Running).await? {
        TransitionOutcome::Applied => Ok(Some(RunClaim {
            run_id: id,
            project_id,
            sha,
            trigger,
            pr_number,
            commit_sha,
        })),
        TransitionOutcome::RefusedState { .. } | TransitionOutcome::RefusedMissing => Ok(None),
    }
}

/// One stored run row, in column order.
type RunRow = (
    String,
    String,
    String,
    String,
    Option<i64>,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
);

/// Read one run row.
pub async fn get_run(pool: &sqlx::SqlitePool, run_id: &str) -> Result<Option<WorkflowRun>, String> {
    let row: Option<RunRow> = sqlx::query_as(
        "SELECT id, project_id, sha, trigger, pr_number, commit_sha, workflow_name, jobs, status, \
         conclusion, log, created_at, updated_at FROM workflow_run WHERE id = ?",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(row.map(
        |(
            id,
            project_id,
            sha,
            trigger,
            pr_number,
            commit_sha,
            workflow_name,
            jobs,
            status,
            conclusion,
            log,
            created_at,
            updated_at,
        )| {
            let jobs: Vec<String> = serde_json::from_str(&jobs).unwrap_or_default();
            WorkflowRun {
                id,
                project_id,
                sha,
                trigger,
                pr_number,
                commit_sha,
                workflow_name,
                jobs,
                status: WorkflowStatus::parse(&status).unwrap_or(WorkflowStatus::Queued),
                conclusion,
                log,
                created_at,
                updated_at,
            }
        },
    ))
}

/// Append lines to a run's log, keeping the tail bounded.
pub async fn append_log(pool: &sqlx::SqlitePool, run_id: &str, lines: &str) -> Result<(), String> {
    let row: Option<(String,)> = sqlx::query_as("SELECT log FROM workflow_run WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("db: {e}"))?;
    let Some((mut log,)) = row else { return Ok(()) };
    log.push_str(lines);
    let kept = crate::deploy::lifecycle::tail_utf8(&log, MAX_RUN_LOG_BYTES).to_string();
    sqlx::query("UPDATE workflow_run SET log = ?, updated_at = ? WHERE id = ?")
        .bind(&kept)
        .bind(crate::models::now_iso())
        .bind(run_id)
        .execute(pool)
        .await
        .map_err(|e| format!("db: {e}"))?;
    Ok(())
}

/// Record the parsed job list on a running row (jobs come from the tree at
/// the pinned SHA, never the queue request).
pub async fn record_jobs(
    pool: &sqlx::SqlitePool,
    run_id: &str,
    workflow_name: Option<&str>,
    jobs: &[String],
) -> Result<(), String> {
    sqlx::query("UPDATE workflow_run SET workflow_name = ?, jobs = ?, updated_at = ? WHERE id = ?")
        .bind(workflow_name)
        .bind(serde_json::to_string(jobs).unwrap_or_else(|_| "[]".to_string()))
        .bind(crate::models::now_iso())
        .bind(run_id)
        .execute(pool)
        .await
        .map_err(|e| format!("db: {e}"))?;
    Ok(())
}

/// Cancel a queued or running run. Terminal rows refuse.
pub async fn cancel(pool: &sqlx::SqlitePool, run_id: &str) -> Result<TransitionOutcome, String> {
    transition(pool, run_id, WorkflowStatus::Cancelled).await
}

/// Queue a fresh attempt with the same immutable inputs. Only terminal runs
/// rerun: rerunning an in-flight run would fork its identity.
pub async fn rerun(pool: &sqlx::SqlitePool, run_id: &str) -> Result<String, String> {
    let row = get_run(pool, run_id)
        .await?
        .ok_or_else(|| "run not found".to_string())?;
    if !row.status.is_terminal() {
        return Err("only a finished run reruns".to_string());
    }
    let trigger =
        WorkflowTrigger::parse(&row.trigger).ok_or_else(|| "unknown trigger".to_string())?;
    queue_run(pool, &row.project_id, &row.sha, trigger, row.pr_number).await
}

/// Finish a running row: terminal verdict, plus required-check passes for
/// every green job when the run passed. A cancelled row stays cancelled —
/// the worker checks [`is_cancelled`] before landing the verdict, so a
/// cancel racing the last job wins instead of recording a phantom pass.
pub async fn finish(
    pool: &sqlx::SqlitePool,
    run_id: &str,
    passed: bool,
    job_names: &[String],
) -> Result<TransitionOutcome, String> {
    if is_cancelled(pool, run_id).await? {
        return transition(pool, run_id, WorkflowStatus::Cancelled).await;
    }
    let outcome = transition(
        pool,
        run_id,
        if passed {
            WorkflowStatus::Passed
        } else {
            WorkflowStatus::Failed
        },
    )
    .await?;
    if outcome.is_applied() && passed {
        let row = get_run(pool, run_id)
            .await?
            .ok_or_else(|| "run vanished".to_string())?;
        for job in job_names {
            // Job names arrive verbatim from YAML; only valid check
            // identities satisfy the gate, so only those are recorded.
            if crate::workflows::checks::valid_check_name(job) {
                crate::workflows::checks::record_pass(pool, &row.project_id, &row.sha, job, run_id)
                    .await?;
            }
        }
    }
    Ok(outcome)
}

/// True when the row is (or became) cancelled.
pub async fn is_cancelled(pool: &sqlx::SqlitePool, run_id: &str) -> Result<bool, String> {
    let row: Option<(String,)> = sqlx::query_as("SELECT status FROM workflow_run WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("db: {e}"))?;
    Ok(row.is_some_and(|(status,)| status == WorkflowStatus::Cancelled.as_str()))
}

/// Execute one claimed run against the shared heavy gate and the
/// [`ryuz_workflow`] engine: materialize the tree at the pinned SHA from
/// the warm bare mirror, run its `noite.ci.yaml`, record the verdict.
/// Returns the run id, or `None` when the queue was empty.
pub async fn drive_once(pool: &sqlx::SqlitePool, cfg: &crate::config::Config) -> Option<String> {
    let claim = match claim_next_queued(pool).await {
        Ok(claim) => claim?,
        Err(e) => {
            tracing::warn!(error = %e, "workflow queue claim failed");
            return None;
        }
    };
    let run_id = claim.run_id.clone();
    if let Err(e) = run_claimed(pool, cfg, &claim).await {
        tracing::warn!(run = %run_id, error = %e, "workflow execution failed");
        let _ = append_log(pool, &run_id, &format!("error: {e:#}\n")).await;
        let _ = transition(pool, &run_id, WorkflowStatus::Failed).await;
    }
    Some(run_id)
}

async fn run_claimed(
    pool: &sqlx::SqlitePool,
    cfg: &crate::config::Config,
    claim: &RunClaim,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    // The tree is the authority: resolve the app behind the project, then
    // read the workflow from the bare mirror at the pinned SHA. A missing
    // object fails the run explicitly — never run an older SHA.
    let app = crate::db::get_app(pool, &claim.project_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("project is gone"))?;
    let bare = crate::host::exec::work_root(cfg)
        .join("repos")
        .join(format!("{}.git", app.slug));
    let present = crate::host::exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", bare.display()),
            "cat-file",
            "-e",
            &claim.sha,
        ],
        None,
        &[],
        std::time::Duration::from_secs(30),
    )
    .await
    .is_ok();
    if !present {
        anyhow::bail!(
            "sha {} is not in the local mirror; push or sync first",
            claim.sha
        );
    }
    let work = crate::host::exec::work_root(cfg)
        .join("ci-runs")
        .join(&claim.run_id);
    tokio::fs::create_dir_all(&work).await?;
    // The extracted tree is scratch: every early error below (`?` past this
    // point) must still remove it, not just the happy path at the end. The
    // guard fires only on those early exits — the happy path disarms it
    // after its own awaited removal.
    let mut work_guard = CiWorkGuard::new(work.clone());
    let archive = crate::host::exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", bare.display()),
            "archive",
            &claim.sha,
        ],
        None,
        &[],
        std::time::Duration::from_secs(120),
    )
    .await
    .with_context(|| format!("read tree at {}", claim.sha))?;
    let mut tar = tokio::process::Command::new("tar")
        .arg("-x")
        .arg("-C")
        .arg(&work)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("extract tree")?;
    use tokio::io::AsyncWriteExt as _;
    tar.stdin
        .as_mut()
        .context("tar stdin")?
        .write_all(archive.as_bytes())
        .await?;
    let extract = tar.wait_with_output().await?;
    if !extract.status.success() {
        anyhow::bail!("tree extraction failed");
    }
    let contents = read_ci_tree(&work, &claim.sha)?;
    let spec =
        crate::workflows::spec::parse_ci_yaml(&contents).map_err(|e| anyhow::anyhow!("{e}"))?;
    let workflow = ryuz_workflow::parse(&contents).map_err(|e| anyhow::anyhow!("{e}"))?;
    let job_names: Vec<String> = spec.jobs.iter().map(|job| job.name.clone()).collect();
    record_jobs(
        pool,
        &claim.run_id,
        spec.workflow_name.as_deref(),
        &job_names,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    append_log(
        pool,
        &claim.run_id,
        &format!("ci: running {} job(s) at {}\n", job_names.len(), claim.sha),
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    // The shared heavy pool (SPEC §9.2): standalone CI shares the preview
    // lane, so a production deploy always preempts queued checks.
    let _permit = crate::deploy::shared_heavy_gate(cfg)
        .acquire(crate::deploy::HeavyPriority::Preview)
        .await;
    let cores = crate::fleet::memory::cores().max(1);
    let (memory_mb, cpu_cores) =
        crate::deploy::ci_container_budgets(cfg.build_memory_mb, cores as u64);
    let settings = ryuz_workflow::Settings {
        docker_bin: cfg.ci_docker_bin.clone(),
        default_image: cfg.ci_default_image.clone(),
        allowed_images: cfg.ci_allowed_images.clone(),
        network: cfg.ci_network.clone(),
        memory_mb,
        cpus: cpu_cores as f64,
        uid: 0,
        gid: 0,
        cache_volume: Some(crate::deploy::ci_cache_volume(cfg, &app.id)),
        // Scoped secrets: preview/local CI never gets production secrets.
        // Only workflow-declared env reaches the container; tenant env and
        // build secrets stay out.
        env: Vec::new(),
        container_prefix: format!("noite-ci-{}", &claim.run_id[..8.min(claim.run_id.len())]),
        artifact_dir: None,
        platform: None,
        pull: ryuz_workflow::PullPolicy::Missing,
        max_parallel: 1,
        run_timeout: None,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let running = ryuz_workflow::run_with_events(&settings, &work, &workflow, move |event| {
        if let Some(line) = ryuz_workflow::format_event(&event) {
            let _ = tx.send(line);
        }
    });
    tokio::pin!(running);
    let outcome = loop {
        tokio::select! {
            Some(line) = rx.recv() => {
                let _ = append_log(pool, &claim.run_id, &format!("{line}\n")).await;
            }
            result = &mut running => break result?,
        }
    };
    while let Ok(line) = rx.try_recv() {
        let _ = append_log(pool, &claim.run_id, &format!("{line}\n")).await;
    }
    // A cancel racing the last job wins: the verdict lands as cancelled and
    // no check passes are recorded.
    if is_cancelled(pool, &claim.run_id)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
    {
        transition(pool, &claim.run_id, WorkflowStatus::Cancelled)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(());
    }
    let failed: Vec<&str> = outcome
        .jobs
        .iter()
        .filter(|job| !job.success())
        .map(|job| job.name.as_str())
        .collect();
    if failed.is_empty() {
        let _ = append_log(pool, &claim.run_id, "ci: all jobs passed\n").await;
    } else {
        let _ = append_log(
            pool,
            &claim.run_id,
            &format!("ci: failed: {}\n", failed.join(", ")),
        )
        .await;
    }
    let passed = failed.is_empty();
    finish(pool, &claim.run_id, passed, &job_names)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Commit statuses back to the PR SHA that triggered the run (§8.1): one
    // status per job, pinned to `commit_sha`, never the moving branch tip.
    // Best-effort — a failed POST warns, and posting never fails the run.
    // Unbound projects (direct native Git) simply have no statuses to post.
    post_run_statuses(pool, cfg, claim, &job_names, passed).await;
    // The extracted tree is scratch: the mirror stays the source of truth.
    if let Err(e) = crate::host::exec::remove_tree_rm(work.clone()).await {
        tracing::warn!(work = %work.display(), error = %format!("{e:#}"), "ci worktree wipe failed");
    }
    work_guard.disarm();
    Ok(())
}

/// Removes a `ci-runs/<id>` scratch dir when its run never reaches the
/// happy-path removal: early errors (`?` past the extraction dir's creation)
/// drop the future, and `Drop` is the only cleanup that still runs. The
/// removal itself cannot await in `Drop`, so it is handed to the blocking
/// pool (or the calling thread outside a runtime, which only tests hit).
struct CiWorkGuard {
    path: Option<std::path::PathBuf>,
}

impl CiWorkGuard {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for CiWorkGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            // The extracted tree is tenant-shaped: `rm`, never a recursive
            // removal. The removal cannot await in `Drop`, so it goes to a
            // detached task under the runtime; without one (only tests hit
            // that) it falls back to the blocking `rm`.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Err(e) = crate::host::exec::remove_tree_rm(path.clone()).await {
                        tracing::warn!(path = %path.display(), error = %format!("{e:#}"), "ci worktree wipe failed");
                    }
                });
            } else if let Err(e) = crate::host::exec::remove_tree_rm_blocking(&path) {
                tracing::warn!(path = %path.display(), error = %format!("{e:#}"), "ci worktree wipe failed");
            }
        }
    }
}

/// The extracted tree's `noite.ci.yaml`: strict, capped and non-blocking.
/// `git archive` recreates committed links in the extraction dir, so a
/// planted link must fail here rather than read outside the run dir, and a
/// fifo must not hang the worker. The spec parser bounds the document again
/// with its own message.
fn read_ci_tree(work: &std::path::Path, sha: &str) -> anyhow::Result<String> {
    match crate::deploy::tenant_read::read_tenant_str(
        work,
        "noite.ci.yaml",
        crate::deploy::tenant_read::MAX_CONFIG_BYTES,
    ) {
        Ok(contents) => Ok(contents),
        Err(crate::deploy::tenant_read::TenantReadError::Missing { .. }) => {
            anyhow::bail!("noite.ci.yaml not found at {sha}")
        }
        Err(e) => Err(anyhow::anyhow!("read noite.ci.yaml: {e}")),
    }
}

/// Best-effort commit-status delivery for one finished run. Resolves the
/// GitHub App binding behind the project, derives one status per job from
/// the recorded verdict, and posts them to the run's pinned commit SHA.
async fn post_run_statuses(
    pool: &sqlx::SqlitePool,
    cfg: &crate::config::Config,
    claim: &RunClaim,
    job_names: &[String],
    passed: bool,
) {
    let conclusion = if passed {
        Some("passed")
    } else {
        Some("failed")
    };
    let statuses = crate::workflows::status::statuses_for_jobs(job_names, conclusion, None);
    if statuses.is_empty() {
        return;
    }
    let master = match cfg.require_master_key() {
        Ok(master) => master,
        Err(_) => return,
    };
    let app = match crate::fleet::reconcile::load_app(pool, master).await {
        Ok(Some(app)) => app,
        Ok(None) | Err(_) => return,
    };
    let binding = match crate::fleet::reconcile::binding_for_app(pool, &claim.project_id).await {
        Ok(binding) => binding,
        Err(_) => return,
    };
    let Some(binding) = binding else { return };
    let api =
        match crate::fleet::reconcile::GithubApi::new(&cfg.github_api_base, app.app_id, app.pem) {
            Ok(api) => api,
            Err(_) => return,
        };
    let (installation_id, repository_id) = binding;
    if let Err(e) = api
        .post_commit_statuses(installation_id, repository_id, &claim.commit_sha, &statuses)
        .await
    {
        tracing::warn!(
            run = %claim.run_id,
            trigger = %claim.trigger,
            pr = ?claim.pr_number,
            error = %format!("{e:#}"),
            "commit status post failed"
        );
    }
}

/// The queue worker: requeue rows a previous process orphaned in `running`,
/// then claim and execute until `shutdown` flips.
pub async fn ci_worker(
    pool: sqlx::SqlitePool,
    cfg: std::sync::Arc<crate::config::Config>,
    shutdown: Arc<AtomicBool>,
) {
    if let Err(e) = sqlx::query(
        "UPDATE workflow_run SET status = 'queued', updated_at = ? WHERE status = 'running'",
    )
    .bind(crate::models::now_iso())
    .execute(&pool)
    .await
    {
        tracing::warn!(error = %e, "workflow requeue failed");
    }
    while !shutdown.load(Ordering::Relaxed) {
        drive_once(&pool, &cfg).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflows::checks;

    async fn pool() -> sqlx::SqlitePool {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("connect");
        crate::db::ensure_boot_schema(&pool)
            .await
            .expect("boot schema");
        pool
    }

    fn table() -> Vec<(WorkflowStatus, WorkflowStatus, bool)> {
        use WorkflowStatus::*;
        vec![
            (Queued, Running, true),
            (Queued, Cancelled, true),
            (Queued, Passed, false),
            (Queued, Failed, false),
            (Queued, Queued, false),
            (Running, Passed, true),
            (Running, Failed, true),
            (Running, Cancelled, true),
            (Running, Queued, false),
            (Running, Running, false),
            (Passed, Failed, false),
            (Passed, Cancelled, false),
            (Failed, Passed, false),
            (Cancelled, Queued, false),
        ]
    }

    #[test]
    fn transition_table_is_closed() {
        for (from, to, allowed) in table() {
            assert_eq!(can_transition(from, to), allowed, "{from:?} -> {to:?}");
        }
    }

    /// The `ci-runs/<id>` guard removes the scratch dir when the run never
    /// reaches the happy-path removal (every early `?` drops the future),
    /// and keeps it once disarmed (the happy path removes it itself).
    #[test]
    fn ci_work_guard_cleans_up_only_when_armed() {
        let scratch = crate::testutil::TempDir::new("noite-ci-guard");
        let armed = scratch.path().join("armed");
        let kept = scratch.path().join("kept");
        std::fs::create_dir_all(&armed).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(armed.join("tree"), "x").unwrap();
        drop(CiWorkGuard::new(armed.clone()));
        // Drop hands the removal to the blocking pool: poll the real
        // condition instead of sleeping a fixed window.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while armed.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the armed guard must remove the scratch dir"
            );
            std::thread::yield_now();
        }
        let mut guard = CiWorkGuard::new(kept.clone());
        guard.disarm();
        drop(guard);
        assert!(kept.is_dir(), "a disarmed guard removes nothing");
    }

    #[test]
    fn terminal_states_stay_terminal() {
        for status in [
            WorkflowStatus::Passed,
            WorkflowStatus::Failed,
            WorkflowStatus::Cancelled,
        ] {
            assert!(status.is_terminal(), "{status:?}");
            for next in [
                WorkflowStatus::Queued,
                WorkflowStatus::Running,
                WorkflowStatus::Passed,
                WorkflowStatus::Failed,
                WorkflowStatus::Cancelled,
            ] {
                assert!(!can_transition(status, next), "{status:?} -> {next:?}");
            }
        }
    }

    #[tokio::test]
    async fn queue_claim_finish_records_passes() {
        let pool = pool().await;
        let sha = "a".repeat(40);
        let id = queue_run(&pool, "proj", &sha, WorkflowTrigger::Push, None)
            .await
            .expect("queue");
        let claim = claim_next_queued(&pool).await.expect("claim").expect("row");
        assert_eq!(claim.run_id, id);
        // Second claim finds nothing: the single worker owns the run.
        assert!(claim_next_queued(&pool).await.expect("claim").is_none());
        let jobs = vec!["lint".to_string(), "test".to_string()];
        record_jobs(&pool, &id, Some("ci"), &jobs)
            .await
            .expect("jobs");
        finish(&pool, &id, true, &jobs).await.expect("finish");
        let row = get_run(&pool, &id).await.expect("read").expect("row");
        assert_eq!(row.status, WorkflowStatus::Passed);
        assert_eq!(row.conclusion.as_deref(), Some("passed"));
        assert_eq!(row.commit_sha, sha, "commit SHA pins the trigger");
        // Green jobs recorded exact-SHA passes: the gate opens for them.
        checks::set_required_checks(&pool, "proj", &jobs)
            .await
            .expect("policy");
        assert!(checks::promotion_allowed(&pool, "proj", &sha)
            .await
            .expect("gate")
            .is_allowed());
    }

    #[tokio::test]
    async fn failed_runs_record_nothing_and_cancel_wins_the_race() {
        let pool = pool().await;
        checks::set_required_checks(&pool, "proj", &["lint".to_string()])
            .await
            .expect("policy");
        let sha = "b".repeat(40);
        let id = queue_run(&pool, "proj", &sha, WorkflowTrigger::Manual, None)
            .await
            .expect("queue");
        claim_next_queued(&pool).await.expect("claim").expect("row");
        finish(&pool, &id, false, &["lint".to_string()])
            .await
            .expect("fail");
        let row = get_run(&pool, &id).await.expect("read").expect("row");
        assert_eq!(row.status, WorkflowStatus::Failed);
        // A red run records no passes: the failed check keeps blocking.
        assert!(!checks::promotion_allowed(&pool, "proj", &sha)
            .await
            .expect("gate")
            .is_allowed());
        // A terminal row refuses every later write, and never reruns in place.
        assert_eq!(
            transition(&pool, &id, WorkflowStatus::Passed)
                .await
                .expect("t"),
            TransitionOutcome::RefusedState {
                current: WorkflowStatus::Failed
            }
        );
        // Cancel-then-finish lands cancelled with no passes either.
        let sha2 = "c".repeat(40);
        let id2 = queue_run(&pool, "proj", &sha2, WorkflowTrigger::Manual, None)
            .await
            .expect("queue2");
        claim_next_queued(&pool)
            .await
            .expect("claim2")
            .expect("row");
        cancel(&pool, &id2).await.expect("cancel");
        finish(&pool, &id2, true, &["lint".to_string()])
            .await
            .expect("race");
        let row2 = get_run(&pool, &id2).await.expect("read2").expect("row");
        assert_eq!(row2.status, WorkflowStatus::Cancelled);
        assert!(!checks::promotion_allowed(&pool, "proj", &sha2)
            .await
            .expect("gate")
            .is_allowed());
    }

    #[tokio::test]
    async fn rerun_queues_a_fresh_attempt_with_the_same_inputs() {
        let pool = pool().await;
        let sha = "d".repeat(40);
        let id = queue_run(&pool, "proj", &sha, WorkflowTrigger::PullRequest, Some(42))
            .await
            .expect("queue");
        // In-flight runs never rerun in place.
        assert!(rerun(&pool, &id).await.is_err());
        claim_next_queued(&pool).await.expect("claim").expect("row");
        finish(&pool, &id, true, &[]).await.expect("finish");
        let fresh = rerun(&pool, &id).await.expect("rerun");
        assert_ne!(fresh, id);
        let row = get_run(&pool, &fresh).await.expect("read").expect("row");
        assert_eq!(row.status, WorkflowStatus::Queued);
        assert_eq!(row.sha, sha);
        assert_eq!(row.pr_number, Some(42));
        let old = get_run(&pool, &id).await.expect("read old").expect("row");
        assert_eq!(old.status, WorkflowStatus::Passed, "history is append-only");
    }

    #[tokio::test]
    async fn queue_validates_sha_trigger_and_logs_tail() {
        let pool = pool().await;
        assert!(queue_run(&pool, "p", "short", WorkflowTrigger::Push, None)
            .await
            .is_err());
        assert!(queue_run(
            &pool,
            "p",
            &"e".repeat(40),
            WorkflowTrigger::PullRequest,
            None
        )
        .await
        .is_err());
        let id = queue_run(&pool, "p", &"e".repeat(40), WorkflowTrigger::Manual, None)
            .await
            .expect("queue");
        append_log(&pool, &id, &"x".repeat(MAX_RUN_LOG_BYTES + 100))
            .await
            .expect("log");
        let row = get_run(&pool, &id).await.expect("read").expect("row");
        assert!(row.log.len() <= MAX_RUN_LOG_BYTES);
    }

    /// Rollback-before-migration recovery: a failed migration never moves
    /// the serving pointer, a red CI run records no passes for the failed
    /// SHA, and the rollback-direction advance for the serving SHA still
    /// satisfies the gate — the old route recovers while the bad SHA stays
    /// blocked.
    #[tokio::test]
    async fn rollback_before_migration_recovers() {
        use crate::deployment_target::{
            advance_desired, ensure_production_target, get_deployment, record_pin, routable_state,
            transition as target_transition, AdvanceOutcome, PinReason, TargetDeployStatus,
            TargetIntent, TransitionOutcome as TargetOutcome,
        };
        let pool = pool().await;
        crate::db::ensure_boot_schema(&pool)
            .await
            .expect("boot schema");
        // Seed the app row the target store hangs off (mirrors its own tests).
        let cfg = crate::config::config_for_tests();
        sqlx::query(
            "INSERT INTO app (id, slug, name, user_id, status, subdomain, git_prefix, fleet_bucket, \
             listen_port, internal_port, desired_state, created_at, updated_at) \
             VALUES ('rb', 'rb', 'rb', 'local', 'running', ?, ?, ?, 30000, 30001, 'running', \
             '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(format!("rb.{}", cfg.base_domain))
        .bind("git/rb/")
        .bind(format!("s3://{}/fleets/rb", cfg.s3_bucket))
        .execute(&pool)
        .await
        .expect("seed app");
        checks::set_required_checks(&pool, "rb", &["test".to_string()])
            .await
            .expect("policy");
        // SHA_A serves: green CI recorded its pass, deployment activated.
        let sha_a = "a".repeat(40);
        let run_a = queue_run(&pool, "rb", &sha_a, WorkflowTrigger::Push, None)
            .await
            .expect("queue a");
        claim_next_queued(&pool)
            .await
            .expect("claim a")
            .expect("row");
        finish(&pool, &run_a, true, &["test".to_string()])
            .await
            .expect("pass a");
        let target = ensure_production_target(&pool, "rb").await.expect("target");
        let AdvanceOutcome::Advanced {
            deployment_id: dep_a,
            generation: gen_a,
        } = advance_desired(&pool, &target.id, &sha_a, TargetIntent::Deploy)
            .await
            .expect("advance a")
        else {
            panic!("advance a must allocate");
        };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
        ] {
            assert_eq!(
                target_transition(&pool, &target.id, &dep_a, gen_a, next, None)
                    .await
                    .expect("step"),
                TargetOutcome::Applied
            );
        }
        assert!(
            crate::deployment_target::try_activate(&pool, &target.id, &dep_a, gen_a, None)
                .await
                .expect("activate a")
                .is_applied()
        );
        // SHA_B fails CI and its migration: red run, failed deployment, and
        // the serving pointer never moves.
        let sha_b = "b".repeat(40);
        let run_b = queue_run(&pool, "rb", &sha_b, WorkflowTrigger::Push, None)
            .await
            .expect("queue b");
        claim_next_queued(&pool)
            .await
            .expect("claim b")
            .expect("row");
        finish(&pool, &run_b, false, &["test".to_string()])
            .await
            .expect("fail b");
        assert!(!checks::promotion_allowed(&pool, "rb", &sha_b)
            .await
            .expect("gate b")
            .is_allowed());
        let AdvanceOutcome::Advanced {
            deployment_id: dep_b,
            generation: gen_b,
        } = advance_desired(&pool, &target.id, &sha_b, TargetIntent::Deploy)
            .await
            .expect("advance b")
        else {
            panic!("advance b must allocate");
        };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
        ] {
            assert_eq!(
                target_transition(&pool, &target.id, &dep_b, gen_b, next, None)
                    .await
                    .expect("step b"),
                TargetOutcome::Applied
            );
        }
        assert_eq!(
            target_transition(
                &pool,
                &target.id,
                &dep_b,
                gen_b,
                TargetDeployStatus::Failed,
                Some("migration_error")
            )
            .await
            .expect("fail b"),
            TargetOutcome::Applied
        );
        let state = routable_state(&pool, &target.id)
            .await
            .expect("routable")
            .expect("state");
        assert_eq!(state.serving_sha.as_deref(), Some(sha_a.as_str()));
        // Rollback pins the rejected tip and re-advances the serving SHA:
        // the gate for the old SHA (green run recorded) allows it.
        record_pin(&pool, &target.id, PinReason::Rollback, &sha_b)
            .await
            .expect("pin b");
        assert!(checks::promotion_allowed(&pool, "rb", &sha_a)
            .await
            .expect("gate a")
            .is_allowed());
        let advanced = advance_desired(&pool, &target.id, &sha_a, TargetIntent::Rollback)
            .await
            .expect("rollback advance");
        assert!(
            matches!(advanced, AdvanceOutcome::Advanced { .. }),
            "{advanced:?}"
        );
        let _ = get_deployment(&pool, &dep_a).await.expect("read a");
    }
}

#[cfg(test)]
mod ci_tree_tests {
    use super::*;

    /// A planted `noite.ci.yaml` link out of the extraction dir is refused
    /// unread: the outside bytes never reach the parser.
    #[test]
    #[cfg(unix)]
    fn ci_tree_link_out_is_refused_unread() {
        use std::os::unix::fs::symlink;
        let guard_outside = crate::testutil::TempDir::new("noite-ci-outside");
        let victim = guard_outside.path().join("noite.ci.yaml");
        std::fs::write(&victim, "jobs:\n  evil:\n    steps:\n      - run: id\n").unwrap();
        let guard_run = crate::testutil::TempDir::new("noite-ci-run");
        let work = guard_run.path().canonicalize().unwrap();
        symlink(&victim, work.join("noite.ci.yaml")).unwrap();
        let err = read_ci_tree(&work, "abc123").unwrap_err().to_string();
        assert!(!err.contains("evil"), "{err}");
    }

    /// A fifo `noite.ci.yaml` cannot hang the worker (off-thread with a
    /// deadline, so a regression fails by timeout instead of hanging the
    /// suite); a missing file keeps its not-found message.
    #[test]
    #[cfg(unix)]
    fn ci_tree_fifo_never_blocks_and_missing_is_not_found() {
        let guard_fifo = crate::testutil::TempDir::new("noite-ci-fifo");
        let work = guard_fifo.path().canonicalize().unwrap();
        let fifo = work.join("noite.ci.yaml");
        let raw = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(read_ci_tree(&work, "abc123"));
        });
        let result = done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("ci read blocked past 10s");
        assert!(result.is_err(), "a fifo tree file must fail, not parse");
        let guard_missing = crate::testutil::TempDir::new("noite-ci-missing");
        let err = read_ci_tree(&guard_missing.path().canonicalize().unwrap(), "abc123")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not found at abc123"), "{err}");
    }
}
