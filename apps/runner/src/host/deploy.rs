use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;

use crate::config::Config;
use crate::db;
use crate::deployment_target::{
    fail_if_queued, get_deployment, get_target, queued_attempts, record_attempt_deploy_id,
    supersede_claim, transition, FailQueuedOutcome, TargetDeployStatus, TargetDeployment,
    TargetIntent, TargetKind, TransitionOutcome,
};
use crate::host::build_output;
use crate::host::cancel::CANCELLED;
use crate::host::credentials;
use crate::host::exec::{self, Sandbox};
use crate::host::generated_config;
use crate::host::git_store::GitWal;
use crate::host::logs::LogState;
use crate::host::package_manager;
use crate::host::s3;
use crate::host::source;
use crate::host::supervisor::{self, ProcMap};
use crate::host::tenant_d1;
use crate::host::tips::TipBundle;
use crate::host::void_cohost;
use crate::host::void_deploy;
use crate::host::void_migrate;
use crate::host::void_proxy;
use crate::host::void_sandbox;
use crate::host::worker_vars;
use crate::lifecycle::{self, sha_same};
use crate::models::{App, DeployStatus, Environment};
use sqlx::SqlitePool;

/// The workflow file a repo root may carry (read by the deploy).
const CI_CONFIG_NAME: &str = "noite.ci.yaml";

/// The container volume a tenant's CI cache lives in. Keyed by the app id and
/// not the slug: a freed slug is re-created by another tenant, and a
/// slug-keyed volume was inherited by that new app's first build — one
/// tenant's package caches readable by another, and never removed by the
/// delete's wipe (merge-group e2e finding, 2026-11-12). The name also carries
/// this install's tag: two installs can share one container daemon, and each
/// sweep must only see (and remove) the volumes it created.
pub fn ci_cache_volume(cfg: &Config, app_id: &str) -> String {
    format!("{}{app_id}", ci_cache_volume_install_prefix(cfg))
}

/// Every CI cache volume's name starts with this; only the ones carrying this
/// install's tag belong to it.
pub fn ci_cache_volume_prefix() -> &'static str {
    "noite-ci-cache-"
}

/// The per-install volume namespace: [`ci_cache_volume_prefix`] plus the
/// install tag. The tag is stable across restarts and distinct per store
/// (endpoint, bucket, region), exactly like the credential principal tag.
pub fn ci_cache_volume_install_prefix(cfg: &Config) -> String {
    format!(
        "{}{}-",
        ci_cache_volume_prefix(),
        crate::host::credentials::install_tag(
            &cfg.s3_endpoint_as_configured,
            &cfg.s3_bucket,
            &cfg.aws_region
        )
    )
}

/// Effective budgets for one Noite CI container: its memory cap in MiB and
/// its CPU share in cores, sized from config whether or not cgroup
/// containment is active (without containment the cgroup globals stay unset,
/// so the globals-based flags would silently vanish in the lane). `0` keeps
/// the old 1024 MiB fallback, matching the container's `memory_mb`.
pub fn ci_container_budgets(build_memory_mb: u64, cores: u64) -> (u64, u64) {
    let memory_mb = if build_memory_mb == 0 {
        1024
    } else {
        build_memory_mb
    };
    (memory_mb, cores.saturating_sub(1).max(1))
}

/// Per-app exclusive lock shared by deploy and purge/delete so S3 fleets/git
/// never see overlapping writers (ghost LTX / RestoreFailed after partial wipe).
/// A plain mutex: every critical section below is brief and never held across
/// an await, so a blocking lock here always succeeds promptly (and it lets
/// the guard below release synchronously on drop).
pub type AppLock = Arc<Mutex<HashSet<String>>>;

pub type Deploying = AppLock;

pub fn new_deploying() -> Deploying {
    Arc::new(Mutex::new(HashSet::new()))
}

/// Holding the per-app build/delete/rename claim. The claim releases when
/// this drops, so a cancelled, failed or panicked task can never wedge later
/// callers behind a stale "deploy in flight" — a retried delete finishes
/// instead of 409ing forever.
pub struct AppClaim {
    app_id: String,
    deploying: Deploying,
}

impl AppClaim {
    fn take(deploying: &Deploying, app_id: &str) -> Option<Self> {
        let mut claimed = deploying
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if claimed.contains(app_id) {
            return None;
        }
        claimed.insert(app_id.to_string());
        Some(Self {
            app_id: app_id.to_string(),
            deploying: deploying.clone(),
        })
    }
}

impl Drop for AppClaim {
    fn drop(&mut self) {
        deploying_remove(&self.deploying, &self.app_id);
    }
}

fn deploying_remove(deploying: &Deploying, app_id: &str) {
    deploying
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(app_id);
}

/// Heavy-job priority (stack spec §9.2): production deploys preempt previews
/// under load, operator control outranks automation, and background work
/// yields to everything. Lower wins; FIFO within one level.
// REMAINDER (Replay): the queued worker claims `Replay` (and control flows
// claim `Control`/`Background`) once the worker spawn lands; `Production`
// and `Preview` are live via `for_target`.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HeavyPriority {
    Production = 0,
    Control = 1,
    Replay = 2,
    Preview = 3,
    Background = 4,
}

impl HeavyPriority {
    /// The deploy pipeline's lane: production serves traffic, everything
    /// else is a preview or an explicit one-off on a preview fleet. A
    /// rollback is operator authority (§3.2), not a background preview
    /// build: it claims the production lane even when it retires a
    /// preview target, so a rollback always preempts queued previews.
    pub fn for_deploy(target: &DeployTarget, trigger: DeployTrigger) -> Self {
        if trigger == DeployTrigger::Rollback {
            return Self::Production;
        }
        Self::for_target(target)
    }

    /// The deploy pipeline's lane: production serves traffic, everything
    /// else is a preview or an explicit one-off on a preview fleet.
    pub fn for_target(target: &DeployTarget) -> Self {
        match target {
            DeployTarget::Production => Self::Production,
            DeployTarget::Environment(_) => Self::Preview,
        }
    }
}

struct HeavyWaiter {
    priority: HeavyPriority,
    seq: u64,
    tx: tokio::sync::oneshot::Sender<()>,
}

struct HeavyState {
    permits: usize,
    next_seq: u64,
    queue: std::collections::VecDeque<HeavyWaiter>,
}

/// Priority semaphore for heavy jobs (stack spec §9.2): builds, CI jobs and
/// dual-fleet Replay runs share one bounded pool so they cannot stack and
/// OOM production. Unlike a plain semaphore, a queued production deploy
/// jumps ahead of queued previews: under pressure the pool drains previews
/// first and production never waits behind them. Cancellation is safe — a
/// dropped waiter is skipped when its turn comes, and its permit passes on.
pub struct HeavyGate {
    state: std::sync::Mutex<HeavyState>,
}

impl HeavyGate {
    pub fn new(permits: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(HeavyState {
                permits: permits.max(1),
                next_seq: 0,
                queue: std::collections::VecDeque::new(),
            }),
        }
    }

    /// Queue depth, for tests and `/ready`: how many heavy jobs are waiting.
    // REMAINDER (Delivery): surfaced on `/ready` with the reconciler loop.
    #[allow(dead_code)]
    pub fn queued(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queue
            .len()
    }

    /// Free permits right now (a hint for log lines, not a reservation).
    pub fn available(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .permits
    }
    /// Hold one permit until the guard drops. Higher priority (lower value)
    /// wins; equal priority is FIFO.
    pub async fn acquire(&self, priority: HeavyPriority) -> HeavyPermit<'_> {
        let rx = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.permits > 0 && state.queue.is_empty() {
                state.permits -= 1;
                None
            } else {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let seq = state.next_seq;
                state.next_seq += 1;
                let pos = state
                    .queue
                    .iter()
                    .position(|w| (w.priority, w.seq) > (priority, seq))
                    .unwrap_or(state.queue.len());
                state.queue.insert(pos, HeavyWaiter { priority, seq, tx });
                Some(rx)
            }
        };
        if let Some(rx) = rx {
            // The gate never closes: the sender is only dropped with the
            // gate itself, so a failure here is a bug, not a shutdown.
            let _ = rx.await;
        }
        HeavyPermit { gate: self }
    }

    fn release(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.permits += 1;
        while state.permits > 0 {
            let Some(waiter) = state.queue.pop_front() else {
                break;
            };
            // A cancelled waiter holds no permit (permits move only on a
            // delivered wake): skip it and offer the permit onward.
            if waiter.tx.send(()).is_ok() {
                state.permits -= 1;
            }
        }
    }
}

/// One held heavy-job permit; returns it on drop, including on cancel.
pub struct HeavyPermit<'a> {
    gate: &'a HeavyGate,
}

impl Drop for HeavyPermit<'_> {
    fn drop(&mut self) {
        self.gate.release();
    }
}

/// One global pool per process (`RUNNER_BUILD_CONCURRENCY`, default 1 per
/// stack spec §9.2). Sized once from the boot config; the permit covers the
/// whole deploy, so S3 upload and migrations never overlap with another
/// app's build either.
fn heavy_gate(cfg: &Config) -> &'static HeavyGate {
    static GATE: std::sync::OnceLock<HeavyGate> = std::sync::OnceLock::new();
    GATE.get_or_init(|| HeavyGate::new(cfg.build_concurrency.max(1) as usize))
}

/// The process's one heavy-job pool (stack spec §9.2) for non-deploy lanes:
/// standalone CI claims it at preview priority so production deploys always
/// preempt queued checks. Same static as the deploy lane — never a second
/// semaphore.
pub fn shared_heavy_gate(cfg: &Config) -> &'static HeavyGate {
    heavy_gate(cfg)
}

pub async fn claim_owned(deploying: &Deploying, app_id: &str) -> Option<AppClaim> {
    AppClaim::take(deploying, app_id)
}

/// Wait up to `timeout` to acquire the lock (delete waits out an in-flight deploy).
pub async fn claim_wait_owned(
    deploying: &Deploying,
    app_id: &str,
    timeout: Duration,
) -> Option<AppClaim> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(claim) = claim_owned(deploying, app_id).await {
            return Some(claim);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub async fn snapshot_claimed(deploying: &Deploying) -> HashSet<String> {
    deploying
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Cadence of the v2 target-deployment driver: prompt enough that a queued
/// trigger serves seconds after queueing (plus the build itself), cheap
/// enough that an idle install notices nothing — one bounded SELECT per tick
/// when nothing is queued.
#[cfg_attr(test, allow(dead_code))] // wired by the main spawn; tests tick `drive_ready_targets_with` directly
pub const TARGET_DRIVER_INTERVAL_SECS: u64 = 5;
/// Queued attempts taken per driver tick, oldest first across all targets.
const TARGET_DRIVER_BATCH: usize = 10;

/// What one driver tick did. Returned (not just logged) so tests assert the
/// outcome without reading process-global state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DriveReport {
    /// Queued rows examined this tick.
    pub checked: usize,
    /// Rows claimed and handed to the pipeline this tick.
    pub driven: usize,
}

/// The v2 target-deployment driver (stack spec §3.2): queued `target_deployment`
/// rows the trigger/reconcile paths advance are driven to activation here,
/// reusing the legacy pipeline (`run_pipeline` under an adopted fence) —
/// never a second pipeline. Exits with the process (shutdown flag), like
/// the replay and CI workers.
#[cfg_attr(test, allow(dead_code))] // wired by the main spawn; tests never run the forever loop
pub async fn run_target_driver_forever(
    pool: SqlitePool,
    cfg: Config,
    wal: GitWal,
    procs: ProcMap,
    logs: LogState,
    deploying: Deploying,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(TARGET_DRIVER_INTERVAL_SECS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let report = drive_ready_targets(&pool, &cfg, &wal, &procs, &logs, &deploying).await;
        if report.driven > 0 {
            tracing::info!(
                checked = report.checked,
                driven = report.driven,
                "target driver tick"
            );
        } else {
            tracing::debug!(checked = report.checked, "target driver tick: idle");
        }
    }
}

/// One driver tick with the production pipeline: claim every drivable queued
/// row and hand it to the legacy stages on its own task, so one build never
/// blocks another target's claim.
#[cfg_attr(test, allow(dead_code))] // tests inject the fake through `drive_ready_targets_with`
pub async fn drive_ready_targets(
    pool: &SqlitePool,
    cfg: &Config,
    wal: &GitWal,
    procs: &ProcMap,
    logs: &LogState,
    deploying: &Deploying,
) -> DriveReport {
    drive_ready_targets_with(
        pool,
        cfg,
        wal,
        procs,
        logs,
        deploying,
        Arc::new(LegacyPipeline),
    )
    .await
}

/// One driver tick with an injected stage runner. Production passes
/// [`LegacyPipeline`] (the real stages); tests pass a fake that walks the
/// fence in memory where the real Cello would run.
async fn drive_ready_targets_with(
    pool: &SqlitePool,
    cfg: &Config,
    wal: &GitWal,
    procs: &ProcMap,
    logs: &LogState,
    deploying: &Deploying,
    executor: Arc<dyn AttemptExecutor>,
) -> DriveReport {
    let mut report = DriveReport::default();
    let queued = match queued_attempts(pool, TARGET_DRIVER_BATCH).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "target driver: queued read failed");
            return report;
        }
    };
    // One task per prepared attempt, so a slow mirror check or S3 read for
    // one target never blocks another's claim; the tick joins them because
    // the heavy gate serializes builds anyway — a tick that returned while
    // builds run would only re-scan rows that are already `Building` and
    // therefore invisible to the next tick.
    let mut joins = tokio::task::JoinSet::new();
    for attempt in &queued {
        report.checked += 1;
        match prepare_attempt(pool, cfg, wal, deploying, attempt).await {
            Ok(Some(prepared)) => {
                report.driven += 1;
                let (pool, cfg, procs, logs) =
                    (pool.clone(), cfg.clone(), procs.clone(), logs.clone());
                let executor = executor.clone();
                joins.spawn(async move {
                    if let Err(e) = executor.execute(&pool, &cfg, &procs, &logs, prepared).await {
                        tracing::error!(error = %format!("{e:#}"), "target driver: pipeline failed");
                    }
                });
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "target driver: prepare failed");
            }
        }
    }
    while joins.join_next().await.is_some() {}
    report
}

/// How one prepared attempt runs its stages. The production impl reuses the
/// legacy pipeline; the test fake walks the generation fence in memory.
#[async_trait::async_trait]
trait AttemptExecutor: Send + Sync {
    async fn execute(
        &self,
        pool: &SqlitePool,
        cfg: &Config,
        procs: &ProcMap,
        logs: &LogState,
        prepared: PreparedAttempt,
    ) -> anyhow::Result<()>;
}

/// [`AttemptExecutor`] for production: the legacy pipeline under the adopted
/// fence — build, checks, staged migrate, guarded activation, edge publish.
#[cfg_attr(test, allow(dead_code))] // tests drive the fake; the pipeline runs in prod and e2e lanes
struct LegacyPipeline;

#[async_trait::async_trait]
impl AttemptExecutor for LegacyPipeline {
    async fn execute(
        &self,
        pool: &SqlitePool,
        cfg: &Config,
        procs: &ProcMap,
        logs: &LogState,
        prepared: PreparedAttempt,
    ) -> anyhow::Result<()> {
        // The attempt's own stop token (registered at claim time) travels
        // with it: a stop between claim and pipeline start is already
        // tripped when the run observes it. The release guard is held to the
        // end of the run so the token survives until the pipeline installs
        // its own.
        let _release = prepared.release;
        run_pipeline(
            pool,
            cfg,
            procs,
            logs,
            prepared.app,
            prepared.target,
            &prepared.object_key,
            &prepared.fetch_ref,
            Some(&prepared.sha),
            prepared.trigger,
            prepared.deploy_id.as_deref(),
            prepared.early_cancel.clone(),
            prepared.claim,
            EnterMode::Adopted(prepared.fence),
        )
        .await;
        Ok(())
    }
}

/// One claimed attempt ready for the pipeline: the app, where it lands, the
/// proven bundle key, the v1 row the run writes, and the exact fence the
/// stages run under.
#[cfg_attr(test, allow(dead_code))] // the fake reads sha/trigger/fence; the pipeline reads the rest
struct PreparedAttempt {
    app: App,
    target: DeployTarget,
    object_key: String,
    /// The ref the bundle fetches into: the target's git ref, or the
    /// upload ref for Void artifacts (never a real branch).
    fetch_ref: String,
    sha: String,
    trigger: DeployTrigger,
    claim: AppClaim,
    fence: super::target_fence::TargetFence,
    /// The v1 row pre-created at claim time and linked to the attempt, so
    /// the pipeline continues this row instead of minting a second one.
    deploy_id: Option<String>,
    /// The stop token for the pre-created row, registered the moment the
    /// row exists: a stop between claim and pipeline start trips this, so
    /// the run ends in the cancel line instead of failing on a row the
    /// endpoint already closed.
    early_cancel: Option<crate::host::cancel::CancelHandle>,
    /// Holds the `early_cancel` registration until the run ends: dropping
    /// the attempt before the pipeline starts releases the token, so a
    /// later stop answers from the row instead of a stale key.
    release: Option<crate::host::cancel::ReleaseGuard>,
}

/// Claim one queued attempt for this tick, or return `None` (the row stays
/// queued for a later tick or never drives):
/// - the row is still `queued` at its target's `current_generation`
///   (superseded rows never drive — a stale row can neither activate nor
///   publish);
/// - the app exists and is not stopped;
/// - the target maps to a legacy lane (production, or a preview with a live
///   environment row — a preview target without one belongs to the preview
///   slice, not this driver);
/// - the SHA is drivable on this target's ref: the S3 tip bundle under
///   `git/<slug>/<ref>/`, or a commit on the ref's mirrored history
///   (a `Deploy` or `Resume` whose bundle simply hasn't landed yet stays
///   queued; only a `Rollback` to a SHA that is neither listed nor on the
///   ref's history closes as failed);
/// - the app claim and the exact-row (`queued` → `building`, fenced) claim
///   both succeed, and the generation still matches afterwards (a newer
///   generation winning in between supersedes the owned row instead of
///   running it stale).
async fn prepare_attempt(
    pool: &SqlitePool,
    cfg: &Config,
    wal: &GitWal,
    deploying: &Deploying,
    attempt: &TargetDeployment,
) -> anyhow::Result<Option<PreparedAttempt>> {
    let Some(target_row) = get_target(pool, &attempt.target_id).await? else {
        return Ok(None);
    };
    if target_row.current_generation != attempt.generation {
        return Ok(None);
    }
    let Some(row) = get_deployment(pool, &attempt.id).await? else {
        return Ok(None);
    };
    if row.status != TargetDeployStatus::Queued || row.generation != target_row.current_generation {
        return Ok(None);
    }
    let Some(app) = db::get_app(pool, &target_row.app_id).await? else {
        return Ok(None);
    };
    if app.is_stopped() {
        return Ok(None);
    }
    // Branch mapping from the target's source ref: production follows
    // `refs/heads/main` (the legacy production ref), previews their branch.
    let (target, git_ref) = match target_row.kind {
        TargetKind::Production => (DeployTarget::Production, "refs/heads/main".to_string()),
        TargetKind::Preview => {
            let Some(env) =
                db::get_environment_by_ref(pool, &app.id, &target_row.source_ref).await?
            else {
                return Ok(None);
            };
            let git_ref = env.git_ref.clone();
            (DeployTarget::Environment(Box::new(env)), git_ref)
        }
    };
    let trigger = match row.intent {
        TargetIntent::Rollback => DeployTrigger::Rollback,
        TargetIntent::Deploy | TargetIntent::Resume | TargetIntent::Upload => {
            DeployTrigger::Explicit
        }
    };
    // The SHA must be drivable before the driver spends a heavy slot:
    // only a bundle the store holds under this ref — or a SHA on this
    // ref's pushed history, whose objects the pipeline reads from the
    // warm deploy mirror instead — may run. Absence is final for
    // rollbacks: their SHA is historical (a pruned tip bundle never comes
    // back), so the attempt closes as failed with the recovery
    // instruction instead of wedging queued behind an idle-looking
    // driver. A `Deploy` or `Resume` whose bundle simply hasn't landed yet
    // (reconcile and trigger paths queue the row before the mirror push
    // lays the bundle) stays queued until it outlives
    // `missing_bundle_grace_s` from its creation — including when the push
    // mirror cannot judge the ref at all (a first mirror push that never
    // arrives, a deleted ref), so a commit that never reached the runner
    // surfaces instead of wedging silently. An unreadable listing
    // is a store outage: the row stays queued until the listing succeeds
    // again, but wall-clock age keeps accruing, so a row older than the
    // grace closes on the first healthy tick. Every close is queued-only
    // at this generation (`fail_if_queued`): a concurrent fence adoption
    // that already moved the row to `Building` owns the attempt and is
    // never overwritten. A push mirror too cold to judge still never
    // fails a rollback — it stays queued.
    // Upload artifacts (stack spec §13): Void-created projects drive
    // content-addressed bundles outside every watched ref prefix. The
    // store listing is authoritative — no mirror, no pushed history, and
    // no git ref is ever rewritten. Intent-agnostic, so rollback and
    // re-drive of an upload serve the same artifact. Non-Void projects
    // never reach this branch: their bundles live under ref prefixes.
    let void_marked = crate::api::void_platform::drive::is_void_project(pool, &app.id)
        .await
        .unwrap_or(false);
    let (object_key, fetch_ref) = if void_marked {
        let key = match gate_upload(cfg, &app.slug, &app.id, &row.sha).await {
            UploadGate::Ready(key) => key,
            UploadGate::StoreUnavailable => return Ok(None),
            UploadGate::Missing => {
                let detail = format!(
                    "no upload artifact {} for this project in the store (upload bundles are never pruned): re-run `void deploy` to upload it again",
                    row.sha,
                );
                close_missing(pool, &app.slug, &target_row.id, &row, &detail).await?;
                return Ok(None);
            }
        };
        (key, crate::api::void_platform::drive::upload_ref(&row.sha))
    } else {
        let key = match gate_bundle(cfg, wal, &app.slug, &git_ref, &row.sha).await {
            BundleGate::Ready(key) => key,
            BundleGate::StoreUnavailable => return Ok(None),
            BundleGate::NotFinal if row.intent == TargetIntent::Rollback => {
                tracing::debug!(
                    slug = %app.slug,
                    sha = %row.sha,
                    git_ref = %git_ref,
                    "target driver: push mirror cannot judge this ref yet; leaving queued",
                );
                return Ok(None);
            }
            BundleGate::Missing if row.intent == TargetIntent::Rollback => {
                let detail = format!(
                    "no bundle for {} under {} and the local mirrors cannot serve it \
                 (tip bundles are pruned on newer pushes, and it is not on {}'s pushed \
                 history or its objects are absent locally): the rollback target is \
                 unavailable; push the commit to {} or land it as a new commit, \
                 then deploy it",
                    row.sha, git_ref, git_ref, git_ref,
                );
                close_missing(pool, &app.slug, &target_row.id, &row, &detail).await?;
                return Ok(None);
            }
            // A deploy or resume outlives the grace with no bundle and no
            // resolvable ref: the commit provably never reached the runner
            // (a first mirror push that never arrives, a deleted ref), so
            // leaving it queued would wedge it silently.
            BundleGate::Missing | BundleGate::NotFinal
                if row.intent != TargetIntent::Rollback
                    && row_outlived_grace(&row, cfg.missing_bundle_grace_s) =>
            {
                let detail = format!(
                    "commit {} never reached {} (no bundle within {}): push the commit \
                 to {} and trigger the deploy again",
                    row.sha,
                    git_ref,
                    render_grace(cfg.missing_bundle_grace_s),
                    git_ref,
                );
                close_missing(pool, &app.slug, &target_row.id, &row, &detail).await?;
                return Ok(None);
            }
            BundleGate::Missing | BundleGate::NotFinal => return Ok(None),
        };
        (key, git_ref.clone())
    };
    // One deploy per app at a time; a busy app keeps its queued row for the
    // next tick instead of failing it.
    let Some(claim) = claim_owned(deploying, &app.id).await else {
        return Ok(None);
    };
    // Claim the exact row under its generation: a concurrent advance that
    // queued a newer SHA refuses here, and the row stays queued (it is
    // superseded by the advance itself) instead of forking a second attempt.
    match transition(
        pool,
        &target_row.id,
        &row.id,
        row.generation,
        TargetDeployStatus::Building,
        None,
    )
    .await?
    {
        TransitionOutcome::Applied => {}
        TransitionOutcome::RefusedStale { .. } | TransitionOutcome::RefusedState { .. } => {
            return Ok(None);
        }
    }
    // A newer generation winning between the read and the claim must not run
    // stale: supersede the owned row and leave the winner to its own tick.
    let latest = get_target(pool, &target_row.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("target {} vanished mid-claim", target_row.id))?;
    if latest.current_generation != row.generation {
        let _ = supersede_claim(pool, &target_row.id, &row.id).await;
        return Ok(None);
    }
    // The v1 row this run writes, pre-created at claim time and linked to the
    // attempt before the pipeline starts: the log read serves exactly this
    // row, and a past-queued attempt always has one. Same shape as the row
    // `run_pipeline` mints for a caller-less run (`Building` + the queued
    // line), so the pipeline continues it instead of minting a second row.
    // Best-effort link: a missed write only degrades the read back to the
    // close reason, and the pipeline's own record below retries it.
    let deploy_id = match db::upsert_deploy(
        pool,
        None,
        &app.id,
        target.environment_id(),
        DeployStatus::Building,
        Some(&row.sha),
        "▸ queued\n",
    )
    .await
    {
        Ok(written) => {
            if let Err(e) =
                record_attempt_deploy_id(pool, &target_row.id, &row.id, row.generation, &written.id)
                    .await
            {
                tracing::warn!(
                    slug = %app.slug,
                    error = %format!("{e:#}"),
                    "target driver: attempt/deploy link write failed"
                );
            }
            Some(written.id)
        }
        Err(e) => {
            tracing::warn!(
                slug = %app.slug,
                error = %format!("{e:#}"),
                "target driver: deploy row pre-create failed; the pipeline mints one"
            );
            None
        }
    };
    // The row is the operator's stop target from the moment it exists (the
    // `deploy_app` rule): register its token now — not when the pipeline
    // starts — so a stop in between trips a live token and the run ends in
    // the cancel line. The guard travels in the attempt, so the token
    // survives until the pipeline installs its own.
    let early_cancel = deploy_id
        .as_deref()
        .map(|id| crate::host::cancel::CANCELS.register(id));
    let release = deploy_id
        .as_deref()
        .map(|id| crate::host::cancel::CANCELS.guard(id));
    Ok(Some(PreparedAttempt {
        app,
        target,
        object_key,
        fetch_ref,
        sha: row.sha.clone(),
        trigger,
        claim,
        fence: super::target_fence::TargetFence {
            target_id: target_row.id.clone(),
            deployment_id: row.id.clone(),
            generation: row.generation,
        },
        deploy_id,
        early_cancel,
        release,
    }))
}

/// What the bundle gate decided for one queued attempt: the S3 tip bundle
/// the push path lays, a SHA on this ref's pushed history (which the
/// pipeline materializes from the warm deploy mirror instead), a store
/// outage the driver must ride out, or a cold mirror it cannot judge yet —
/// never a silent skip. Only rollback attempts fail fast on a
/// healthy-but-empty listing (their SHA is historical and can never land
/// later); `Deploy` and `Resume` rows stay queued until they outlive the
/// missing-bundle grace so a bundle that simply hasn't landed yet still
/// drives.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BundleGate {
    /// Deployable now: the S3 tip bundle, or the canonical key served
    /// from the warm deploy mirror (a rollback past the previous push
    /// still builds — the pipeline skips the download when the objects
    /// are local and the SHA is on the ref's pushed history).
    Ready(String),
    /// The listing succeeded and names no bundle, and the synced mirrors
    /// cannot serve the SHA either: final for rollbacks (fail the
    /// attempt), grace-bound for deploys and resumes.
    Missing,
    /// The push mirror has no resolvable HEAD even after a sync
    /// (wipe/restore with the store still converging, or an empty shell
    /// the sync left behind): no history to judge against, so the row
    /// stays queued — never failed.
    NotFinal,
    /// The listing itself failed, or the mirror sync did: a store outage
    /// retries on a later tick, never fails the attempt.
    StoreUnavailable,
}

/// Prove this SHA is drivable on this target's ref before the driver spends
/// a heavy slot: the exact S3 key the push path lays
/// (`git/<slug>/<ref>/…`), or a commit on the ref's pushed history whose
/// objects sit in the deploy mirror. A missing bundle on a healthy
/// listing fails a rollback attempt, grace-bounds a deploy or resume,
/// and stays queued while a mirror is too cold to judge; an unreadable
/// listing (store outage) always retries.
async fn gate_bundle(
    cfg: &Config,
    wal: &GitWal,
    slug: &str,
    git_ref: &str,
    sha: &str,
) -> BundleGate {
    let key = format!("git/{slug}/{git_ref}/{sha}.bundle");
    let prefix = format!("git/{slug}/{git_ref}/");
    let listing = match s3::s3_list_prefix(cfg, &cfg.s3_bucket, &prefix).await {
        Ok(listing) => listing,
        Err(_) => return BundleGate::StoreUnavailable,
    };
    let value: serde_json::Value = match serde_json::from_str(&listing) {
        Ok(value) => value,
        Err(_) => return BundleGate::StoreUnavailable,
    };
    // A parseable listing is authoritative: S3 names every key under the
    // prefix, so a missing key means the bundle is gone (pruned by a
    // newer push), not merely slow. An absent `Contents` is the empty
    // prefix — equally authoritative.
    let present = value
        .get("Contents")
        .and_then(|c| c.as_array())
        .is_some_and(|contents| {
            contents
                .iter()
                .any(|obj| obj.get("Key").and_then(|k| k.as_str()) == Some(key.as_str()))
        });
    if present {
        return BundleGate::Ready(key);
    }
    match mirror_probe(cfg, wal, slug, git_ref, sha).await {
        MirrorProbe::Ready => BundleGate::Ready(key),
        MirrorProbe::Absent => BundleGate::Missing,
        MirrorProbe::NotFinal => BundleGate::NotFinal,
        MirrorProbe::StoreDown => BundleGate::StoreUnavailable,
    }
}

/// What the upload gate decided for one queued attempt on a Void-created
/// project: the content-addressed bundle the deploy POST laid, the store
/// being unreadable, or a confirmed absence. The listing is authoritative
/// for the `noite-uploads/` prefix (nothing prunes it), so a missing key
/// is final for every intent — never a silent wedge, never a grace wait
/// for a push that will never come.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UploadGate {
    Ready(String),
    StoreUnavailable,
    Missing,
}

async fn gate_upload(cfg: &Config, app_slug: &str, app_id: &str, sha: &str) -> UploadGate {
    let key = crate::api::void_platform::drive::upload_bundle_key(app_slug, app_id, sha);
    let prefix = crate::api::void_platform::drive::upload_bundle_prefix(app_slug, app_id);
    let listing = match s3::s3_list_prefix(cfg, &cfg.s3_bucket, &prefix).await {
        Ok(listing) => listing,
        Err(_) => return UploadGate::StoreUnavailable,
    };
    let present: bool = serde_json::from_str::<serde_json::Value>(&listing)
        .ok()
        .and_then(|v| v.get("Contents")?.as_array().cloned())
        .is_some_and(|contents| {
            contents
                .iter()
                .any(|obj| obj.get("Key").and_then(|k| k.as_str()) == Some(key.as_str()))
        });
    if present {
        UploadGate::Ready(key)
    } else {
        UploadGate::Missing
    }
}

/// What the two-mirror probe found: the push mirror holds the real pushed
/// refs, the deploy mirror the objects the pipeline reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MirrorProbe {
    /// The deploy mirror holds the objects and the SHA is on the ref's
    /// pushed history: the pipeline builds without the S3 bundle.
    Ready,
    /// Both mirrors are warm enough to judge and the SHA is not servable:
    /// not on the pushed history, or objects the pipeline reads are
    /// absent. Final.
    Absent,
    /// The push mirror has no resolvable HEAD even after a sync
    /// (wipe/restore with the store still converging, or an empty shell
    /// the sync left behind): no history to judge against. Never
    /// final — the row stays queued.
    NotFinal,
    /// The mirror sync itself failed: treat like a store outage.
    StoreDown,
}

/// True when `rev` resolves to a commit in the bare mirror. Resolvability,
/// not mere existence: a sync against an empty store leaves a dangling
/// HEAD behind, and a dangling ref judges no history.
async fn rev_parse_commit(git_dir: &str, rev: &str) -> bool {
    exec::run_cmd(
        "git",
        &[
            git_dir,
            "rev-parse",
            "--verify",
            &format!("{rev}^{{commit}}"),
        ],
        None,
        &[],
        Duration::from_secs(10),
    )
    .await
    .is_ok()
}

/// The pipeline's warm-mirror read, reused by the driver gate and bound
/// to this target's ref. Two mirrors compose here on purpose:
/// - the deploy mirror (`repos/<slug>.git`) must hold the objects the
///   pipeline will read (`cat-file -e`);
/// - the SHA must be an ancestor of `git_ref` in the push mirror
///   (`git-http/<slug>.git`), which holds the real pushed refs.
///
/// The deploy mirror's own refs cannot answer ancestry: `materialize_bundle`
/// force-moves them on every production run (rollbacks included), so they
/// track the last deploy, not upstream history — reading them would fail a
/// roll-forward between rollbacks and admit branch-deploy commits. When the
/// push mirror's HEAD won't resolve, the probe syncs it through the
/// process WAL (never a second WAL, whose locks wouldn't be shared): a
/// sync error reads as a store outage. What is judged afterwards is the
/// target ref itself, so a preview ref drives while `main` is still
/// unborn; a ref that still won't resolve is not final. Both probes are
/// read-only and bounded; an unknown SHA is simply absent.
async fn mirror_probe(
    cfg: &Config,
    wal: &GitWal,
    slug: &str,
    git_ref: &str,
    sha: &str,
) -> MirrorProbe {
    let push_bare = crate::host::git_http::http_bare(cfg, slug);
    let push_dir = format!("--git-dir={}", push_bare.display());
    // Resolvability, not mere existence: a sync against an empty store
    // leaves a dangling HEAD behind, which judges nothing.
    if !rev_parse_commit(&push_dir, "HEAD").await {
        // Cold or empty-shell push mirror (wipe/restore): rebuild from
        // the store before judging history. Only this case syncs — a
        // warm mirror's refs move on pushes, which the probe reads
        // lock-free.
        if wal.ensure_synced(slug).await.is_err() {
            return MirrorProbe::StoreDown;
        }
        if !rev_parse_commit(&push_dir, git_ref).await {
            return MirrorProbe::NotFinal;
        }
    }
    let deploy_bare = crate::host::source::bare_repo(cfg, slug);
    if !deploy_bare.join("HEAD").exists() {
        return MirrorProbe::NotFinal;
    }
    if exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", deploy_bare.display()),
            "cat-file",
            "-e",
            sha,
        ],
        None,
        &[],
        Duration::from_secs(10),
    )
    .await
    .is_err()
    {
        return MirrorProbe::Absent;
    }
    // Lock-free read of the WAL-managed push mirror: a concurrent push only
    // ever shows the previous ref, which delays a drive by one tick at worst.
    if exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", push_bare.display()),
            "merge-base",
            "--is-ancestor",
            sha,
            git_ref,
        ],
        None,
        &[],
        Duration::from_secs(10),
    )
    .await
    .is_ok()
    {
        MirrorProbe::Ready
    } else {
        MirrorProbe::Absent
    }
}

/// Close a bundleless attempt through the queued-only writer and log the
/// outcome at the level an operator tailing the driver needs: a warning
/// when the row actually closed, debug when a concurrent adoption won the
/// race and owns the attempt now.
async fn close_missing(
    pool: &SqlitePool,
    slug: &str,
    target_id: &str,
    row: &TargetDeployment,
    detail: &str,
) -> anyhow::Result<()> {
    let outcome: FailQueuedOutcome =
        fail_if_queued(pool, target_id, &row.id, row.generation, detail).await?;
    if outcome.is_applied() {
        tracing::warn!(slug = %slug, sha = %row.sha, "target driver: {detail}");
    } else {
        tracing::debug!(
            slug = %slug,
            sha = %row.sha,
            "target driver: row left queued state under the gate; leaving it"
        );
    }
    Ok(())
}

/// True when the row outlived the missing-bundle grace, measured from its
/// creation: the commit then provably never reached the ref. Unparseable
/// or future timestamps fail open (stay queued), never fail the attempt.
fn row_outlived_grace(row: &TargetDeployment, grace_s: u64) -> bool {
    let Ok(created) = chrono::DateTime::parse_from_rfc3339(&row.created_at) else {
        return false;
    };
    let age = chrono::Utc::now().signed_duration_since(created.with_timezone(&chrono::Utc));
    age.num_seconds() >= i64::try_from(grace_s).unwrap_or(i64::MAX)
}

/// Short human form of the grace for attempt errors: "15 min", "2 h", "45 s".
fn render_grace(grace_s: u64) -> String {
    if grace_s >= 3600 && grace_s.is_multiple_of(3600) {
        format!("{} h", grace_s / 3600)
    } else if grace_s.is_multiple_of(60) {
        format!("{} min", grace_s / 60)
    } else {
        format!("{grace_s} s")
    }
}

/// Why a deploy runs. A tip deploy is deduped against the sha already live
/// (the push fast-path and the reconcile poll can both fire for one push); an
/// explicit one (redeploy, branch deploy) always builds, so redeploying the
/// live sha rebuilds it. A rollback advances the target fence with the
/// rollback intent so the operator pin on the rejected tip survives the
/// rollback's own advance (see `host::target_fence`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeployTrigger {
    Tip,
    Explicit,
    Rollback,
}

/// Where a deploy lands: production (the app itself), or one preview
/// environment with its own bucket, ports and git ref. An environment deploy
/// can never rewrite production's bucket, ports or `last_deploy_sha` — the two
/// targets share only the build (serialized per app by [`AppLock`]).
#[derive(Debug, Clone)]
pub enum DeployTarget {
    Production,
    Environment(Box<crate::models::Environment>),
}

impl DeployTarget {
    /// The deploy row's target: `None` (NULL) for production.
    pub fn environment_id(&self) -> Option<&str> {
        match self {
            Self::Production => None,
            Self::Environment(env) => Some(&env.id),
        }
    }

    /// The Cello bucket this deploy writes durability into.
    pub fn bucket(&self, app: &App) -> String {
        match self {
            Self::Production => app.fleet_bucket.clone(),
            Self::Environment(env) => env.fleet_bucket.clone(),
        }
    }

    /// The ref the worktree is materialized at.
    pub fn git_ref(&self) -> &str {
        match self {
            Self::Production => "refs/heads/main",
            Self::Environment(env) => &env.git_ref,
        }
    }

    /// The sha already live for this target (a tip deploy dedupes against it).
    pub fn last_deploy_sha(&self, app: &App) -> Option<String> {
        match self {
            Self::Production => app.last_deploy_sha.clone(),
            Self::Environment(env) => env.last_deploy_sha.clone(),
        }
    }

    pub fn environment(&self) -> Option<&crate::models::Environment> {
        match self {
            Self::Production => None,
            Self::Environment(env) => Some(env),
        }
    }
}

#[allow(clippy::too_many_arguments)] // shared deps threaded by reference; a context struct would only obfuscate this one call site
pub async fn deploy_app(
    pool: &SqlitePool,
    cfg: &Config,
    procs: &ProcMap,
    logs: &LogState,
    deploying: &Deploying,
    app: App,
    target: DeployTarget,
    object_key: &str,
    tip_sha: Option<&str>,
    trigger: DeployTrigger,
    // A deploy row the caller already created (so it could hand the id back
    // immediately). `None` = this run creates its own.
    deploy_id: Option<&str>,
) {
    // A transfer destination embargo has the same consequence as a fence:
    // no build, D1 migration, fleet start or activation may run behind it.
    match crate::db::embargo::active(pool, &app.id).await {
        Ok(None) => {}
        Ok(Some(row)) => {
            if let Some(id) = deploy_id {
                let _ = db::upsert_deploy(
                    pool,
                    Some(id),
                    &app.id,
                    target.environment_id(),
                    DeployStatus::Failed,
                    tip_sha,
                    "ERROR: project is a transfer destination; release it before deploying\n",
                )
                .await;
            }
            tracing::info!(slug = %app.slug, phase = %row.phase, "deploy skip (project embargoed)");
            return;
        }
        Err(e) => {
            if let Some(id) = deploy_id {
                let _ = db::upsert_deploy(
                    pool,
                    Some(id),
                    &app.id,
                    target.environment_id(),
                    DeployStatus::Failed,
                    tip_sha,
                    "ERROR: project write embargo state is unavailable; refusing to deploy\n",
                )
                .await;
            }
            tracing::warn!(slug = %app.slug, error = %e, "deploy skip (embargo read failed)");
            return;
        }
    }
    // A migration fence owns this project's source: no deploy (build, D1
    // migration, fleet start or activation) may run while it is live. This is
    // the executor every deploy path converges on (push, rollback, branch,
    // preview, Void, reconcile), so checking here closes the gate even for a
    // path that queued its row before the fence landed.
    match crate::db::fence::active(pool, &app.id).await {
        Ok(None) => {}
        Ok(Some(_)) => {
            if let Some(id) = deploy_id {
                let _ = db::upsert_deploy(
                    pool,
                    Some(id),
                    &app.id,
                    target.environment_id(),
                    DeployStatus::Failed,
                    tip_sha,
                    "ERROR: project is quiesced for migration; resume it before deploying\n",
                )
                .await;
            }
            tracing::info!(slug = %app.slug, "deploy skip (project quiesced)");
            return;
        }
        Err(e) => {
            // Fail closed: an unreadable fence cannot prove the project is
            // writable, and the same database is required by every deploy
            // step below.
            if let Some(id) = deploy_id {
                let _ = db::upsert_deploy(
                    pool,
                    Some(id),
                    &app.id,
                    target.environment_id(),
                    DeployStatus::Failed,
                    tip_sha,
                    "ERROR: project fence state is unavailable; refusing to deploy\n",
                )
                .await;
            }
            tracing::error!(slug = %app.slug, error = %e, "deploy skip (fence read failed)");
            return;
        }
    }
    // One deploy per app at a time: its builds share the app's build cache,
    // which every deploy prunes when it ends. A deploy someone is watching —
    // the caller pre-created its "queued" row (a rollback, an environment's
    // create or redeploy, a workspace preview) — waits its turn: a preview
    // must not fail because production is building. A background tip deploy
    // has no row and skips; the next reconcile tick picks the tip up again.
    // A caller-made row is the operator's stop target from the moment it
    // exists, so its token is registered before this run waits for the app's
    // claim: a stop during that wait must end in the cancel line, never in a
    // run that starts anyway once the claim frees (the row is already
    // failed, and `Progress` would rewrite it building).
    let early_cancel = deploy_id.map(|id| crate::host::cancel::CANCELS.register(id));
    // Covers every early return below (a claim that times out or is
    // refused): the pre-created row keeps no live token once this run ends.
    let _early_release = deploy_id.map(|id| crate::host::cancel::CANCELS.guard(id));
    let claimed = match deploy_id {
        Some(_) => {
            let wait = Duration::from_millis(crate::lifecycle::DEPLOY_STUCK_MS.unsigned_abs());
            claim_wait_owned(deploying, &app.id, wait).await
        }
        None => claim_owned(deploying, &app.id).await,
    };
    let Some(claim) = claimed else {
        // The caller may be waiting on that pre-created row: close it, or it
        // sits "building" until the stuck-deploy sweep. A row the operator
        // already stopped keeps the stop as its story.
        if let Some(id) = deploy_id {
            let stopped = early_cancel.as_ref().is_some_and(|t| t.is_cancelled());
            let text = if stopped {
                format!("ERROR: {CANCELLED}\n")
            } else {
                "ERROR: deploy skipped, another deploy of this app did not finish in time\n"
                    .to_string()
            };
            let _ = db::upsert_deploy(
                pool,
                Some(id),
                &app.id,
                target.environment_id(),
                if stopped {
                    DeployStatus::Cancelled
                } else {
                    DeployStatus::Failed
                },
                tip_sha,
                &text,
            )
            .await;
        }
        tracing::info!(slug = %app.slug, "deploy skip (in flight)");
        return;
    };
    if early_cancel.as_ref().is_some_and(|t| t.is_cancelled()) {
        // Stopped while queued: the row already says failed (the endpoint
        // wrote it) and nothing may build.
        let mut progress = Progress {
            pool,
            app_id: &app.id,
            cancel: early_cancel.clone(),
            environment_id: target.environment_id().map(str::to_string),
            sha: tip_sha.map(str::to_string),
            id: deploy_id.map(str::to_string),
            step: "queued",
        };
        if let Err(e) = progress.fail(&anyhow::anyhow!(CANCELLED)).await {
            tracing::error!(slug = %app.slug, error = %e, "failed to record the stop of a queued deploy");
        }
        tracing::info!(slug = %app.slug, "deploy skip (cancelled while queued)");
        return;
    }
    let fetch_ref = target.git_ref().to_string();
    run_pipeline(
        pool,
        cfg,
        procs,
        logs,
        app,
        target,
        object_key,
        &fetch_ref,
        tip_sha,
        trigger,
        deploy_id,
        early_cancel,
        claim,
        EnterMode::Auto,
    )
    .await;
}

/// How a pipeline run enters the generation fence. The legacy paths advance
/// (or adopt) through `target_fence::enter`; the v2 driver adopts the exact
/// queued row it claimed, so a concurrent advance can never resurrect a
/// superseded SHA under it.
enum EnterMode {
    /// Advance the desired SHA (coalescing onto an in-flight row, refusing
    /// the pinned tip), exactly as before.
    Auto,
    /// Drive this already-claimed attempt: no advance, no coalesce, no
    /// second row — the stages run under the adopted fence.
    Adopted(super::target_fence::TargetFence),
}

/// Record a pipeline error that fired before the stages ran (the fence
/// refused, the SHA is unreadable): the failure line lands on the caller's
/// row, or on a row created for it when a tip run has none yet — the same
/// terminal state the old create-then-fail order produced.
async fn record_pipeline_error(
    app: &App,
    target: &DeployTarget,
    progress: &mut Progress<'_>,
    err: &anyhow::Error,
) {
    let fleet = fleet_label(app, target);
    tracing::error!(slug = %fleet, step = progress.step, error = %format!("{err:#}"), "deploy failed");
    if let Err(db_e) = progress.fail(err).await {
        tracing::error!(slug = %fleet, error = %db_e, "failed to record deploy failure");
    }
}

/// Whether the target already serves `sha`: a tip run for it builds
/// nothing. Re-read here rather than trusted from the caller — the claim
/// serializes runs, so a concurrent activation in between is observed.
async fn tip_already_live(
    pool: &SqlitePool,
    app: &App,
    target: &DeployTarget,
    sha: &str,
) -> anyhow::Result<bool> {
    let live = match target {
        DeployTarget::Production => {
            let Some(fresh) = db::get_app(pool, &app.id).await? else {
                anyhow::bail!("app {} gone before deploy (deleted?)", app.id);
            };
            fresh.last_deploy_sha
        }
        DeployTarget::Environment(env) => match db::get_environment(pool, &env.id).await? {
            Some(fresh) => fresh.last_deploy_sha,
            None => anyhow::bail!("environment {} gone before deploy", env.id),
        },
    };
    Ok(live.as_deref().is_some_and(|s| sha_same(s, sha)))
}

/// The deploy pipeline after the app claim: wake, fence entry, row, stages,
/// failure record, cache prune. Shared by the legacy entry points (tip,
/// explicit, rollback) and the v2 target driver — one pipeline, decided
/// before the row exists.
#[allow(clippy::too_many_arguments)] // shared deps threaded by reference; a context struct would only obscure the call sites
async fn run_pipeline(
    pool: &SqlitePool,
    cfg: &Config,
    procs: &ProcMap,
    logs: &LogState,
    app: App,
    target: DeployTarget,
    object_key: &str,
    fetch_ref: &str,
    tip_sha: Option<&str>,
    trigger: DeployTrigger,
    deploy_id: Option<&str>,
    early_cancel: Option<crate::host::cancel::CancelHandle>,
    _claim: AppClaim,
    enter: EnterMode,
) {
    // A deploy is activity (SPEC, Scale to zero): wake an asleep app — or
    // preview environment — so the reconcile loop spawns the fleet this
    // release lands in.
    match &target {
        DeployTarget::Production => crate::host::sleep::wake_for_deploy(pool, procs, &app).await,
        DeployTarget::Environment(env) => {
            crate::host::sleep::wake_environment_for_deploy(pool, procs, env).await;
        }
    }
    // Decide before creating the row: a tip run has no caller-made row, so
    // it enters the fence first and only creates its row on `Proceed` — a
    // skip then leaves no row at all. A phantom `success` row would feed
    // `prepare_rollback` and `sweep_needs_tip` as proof the SHA built, so no
    // skip path below may close (or create) one.
    let mut progress = Progress {
        pool,
        app_id: &app.id,
        cancel: None,
        environment_id: target.environment_id().map(str::to_string),
        sha: tip_sha.map(str::to_string),
        id: deploy_id.map(str::to_string),
        step: "fetch",
    };
    let fence = match enter {
        EnterMode::Adopted(fence) => fence,
        EnterMode::Auto => {
            let commit_sha = progress
                .sha
                .clone()
                .or_else(|| {
                    let re = regex::Regex::new(r"(?i)/([0-9a-f]{7,40})\.bundle$").ok()?;
                    re.captures(object_key)
                        .and_then(|c| c.get(1).map(|m| m.as_str().to_lowercase()))
                })
                .ok_or_else(|| anyhow::anyhow!("could not parse commit sha from {object_key}"));
            let commit_sha = match commit_sha {
                Ok(sha) => sha,
                Err(e) => {
                    record_pipeline_error(&app, &target, &mut progress, &e).await;
                    return;
                }
            };
            progress.sha = Some(commit_sha.clone());
            let entered =
                super::target_fence::enter(pool, &app, &target, &commit_sha, trigger).await;
            let entered = match entered {
                Ok(entered) => entered,
                Err(e) => {
                    let e = anyhow::anyhow!("target fence enter failed: {e:#}");
                    record_pipeline_error(&app, &target, &mut progress, &e).await;
                    return;
                }
            };
            match entered {
                super::target_fence::FenceEnter::Proceed(fence) => {
                    // The tip dedupe, decided before the row exists too: an
                    // automatic run for the commit the target already serves
                    // builds nothing. (An explicit deploy or rollback of the
                    // live SHA is a rebuild and runs.) Its fresh attempt is
                    // superseded, and no v1 row is ever created for it.
                    match (
                        trigger == DeployTrigger::Tip,
                        tip_already_live(pool, &app, &target, &commit_sha).await,
                    ) {
                        (true, Ok(true)) => {
                            let _ =
                                supersede_claim(pool, &fence.target_id, &fence.deployment_id).await;
                            if deploy_id.is_some() {
                                // Unreachable for tip runs (`deploy_tip`
                                // passes no row): a caller row must not stay
                                // open either.
                                let _ = progress
                                    .close(
                                        DeployStatus::Cancelled,
                                        "deploy skipped, already at sha\n",
                                    )
                                    .await;
                            }
                            return;
                        }
                        (true, Err(e)) => {
                            record_pipeline_error(&app, &target, &mut progress, &e).await;
                            return;
                        }
                        _ => {}
                    }
                    fence
                }
                super::target_fence::FenceEnter::SkipSameSha => {
                    tracing::info!(
                        slug = %fleet_label(&app, &target),
                        sha = %&commit_sha[..12.min(commit_sha.len())],
                        "deploy skip (same sha already in flight)",
                    );
                    // A tip run owns no row yet: nothing to close. A caller
                    // row closes as cancelled — never success (nothing
                    // built) and never failed (a skip must not count toward
                    // the automatic-deploy pause).
                    if deploy_id.is_some() {
                        let _ = progress
                            .close(
                                DeployStatus::Cancelled,
                                "deploy skipped, another run of this SHA owns the deploy\n",
                            )
                            .await;
                    }
                    return;
                }
                super::target_fence::FenceEnter::RefusedPinned { pinned_sha } => {
                    let e = anyhow::anyhow!(
                        "target is pinned by an operator stop/rollback{}; resume it or push a newer sha",
                        pinned_sha
                            .map(|s| format!(" (pinned: {s})"))
                            .unwrap_or_default(),
                    );
                    record_pipeline_error(&app, &target, &mut progress, &e).await;
                    return;
                }
            }
        }
    };
    // The row must exist before the stages run: it is what the operator's
    // stop acts on, and its id is the cancel key. A tip deploy creates its
    // own row now that every skip decision is behind it.
    let deploy_id = match progress.id.clone() {
        Some(id) => Some(id),
        None => match db::upsert_deploy(
            pool,
            None,
            &app.id,
            target.environment_id(),
            DeployStatus::Building,
            progress.sha.as_deref(),
            "▸ queued\n",
        )
        .await
        {
            Ok(written) => Some(written.id),
            Err(e) => {
                tracing::error!(slug = %app.slug, error = %e, "deploy row create failed");
                None
            }
        },
    };
    // The caller's token (registered before the wait) is the run's token; a
    // tip deploy registers its own now that its row exists.
    let cancel = match early_cancel {
        Some(token) => Some(token),
        None => deploy_id
            .as_deref()
            .map(|id| crate::host::cancel::CANCELS.register(id)),
    };
    // Released when this run ends, whatever id it actually used: a tip
    // deploy created its row above, so naming only the caller-supplied id
    // would leak one live token per background deploy for the life of the
    // process (and leave a stale, still-stoppable key behind).
    let _release = deploy_id
        .as_deref()
        .map(|id| crate::host::cancel::CANCELS.guard(id));
    progress.id = deploy_id.clone();
    progress.cancel = cancel.clone();
    let run = run_entered(
        pool,
        cfg,
        procs,
        logs,
        &app,
        &target,
        object_key,
        fetch_ref,
        &mut progress,
        trigger,
        fence,
    );
    let result = match &cancel {
        Some(token) => crate::host::cancel::with(token.clone(), run).await,
        None => run.await,
    };
    if let Err(e) = &result {
        let fleet = fleet_label(&app, &target);
        tracing::error!(slug = %fleet, step = progress.step, error = %e, "deploy failed");
        if let Err(db_e) = progress.fail(e).await {
            tracing::error!(slug = %fleet, error = %db_e, "failed to record deploy failure");
        }
    }
    // T5.1: the build just populated the persistent cache; prune it back to
    // the cap now, on success and on failure alike. The claim releases when
    // `_claim` drops at the end of this function (or on any early return,
    // cancel or panic above).
    exec::prune_build_cache(&exec::build_cache_dir(cfg, &app.slug), cfg.build_cache_mb);
}

/// Log label for a target: the slug, or `slug.label` for an environment.
fn fleet_label(app: &App, target: &DeployTarget) -> String {
    match target.environment() {
        Some(env) => format!("{}.{}", app.slug, env.label),
        None => app.slug.clone(),
    }
}

/// The row the deploy targets, re-read after staging: for a preview, the
/// environment's row (a delete raced this build). The fleet must still be
/// wanted before it (re)starts — the staged migrate below can start a
/// stopped fleet — so the Void path checks before its migrate, and every
/// other path right after its own stage-and-activate.
async fn load_deploy_target(
    pool: &SqlitePool,
    procs: &ProcMap,
    app: &App,
    target: &DeployTarget,
) -> anyhow::Result<Option<Environment>> {
    match target {
        DeployTarget::Production => {
            if supervisor::app_teardown_began(procs, &app.id).await {
                anyhow::bail!("app {} is being deleted; skipping fleet start", app.id);
            }
            if db::get_app(pool, &app.id).await?.is_none() {
                anyhow::bail!("app {} deleted during deploy; skipping fleet start", app.id);
            }
            Ok(None)
        }
        DeployTarget::Environment(env) => match db::get_environment(pool, &env.id).await? {
            Some(fresh) => {
                if supervisor::env_teardown_began(procs, &env.id).await
                    || supervisor::app_teardown_began(procs, &env.app_id).await
                {
                    anyhow::bail!(
                        "environment {} is being torn down; skipping fleet start",
                        env.id
                    );
                }
                Ok(Some(fresh))
            }
            None => anyhow::bail!(
                "environment {} deleted during deploy; skipping fleet start",
                env.id
            ),
        },
    }
}

/// The deploy row one run writes to and the step it is in: every line of the
/// run, its failure included, lands on that one row, and the failure names
/// the step (`fetch`, `install`, `build`, `convert`, `generate`, `release`, `deploy`,
/// `start`, `migrate`).
struct Progress<'a> {
    pool: &'a SqlitePool,
    app_id: &'a str,
    /// The operator's stop button for this run; `None` only for a deploy the
    /// registry never saw (cannot happen: `deploy_app` registers before the
    /// pipeline starts).
    cancel: Option<crate::host::cancel::CancelHandle>,
    /// The environment this run targets; `None` is production. Decides which
    /// row the status lands on (the app, or the environment).
    environment_id: Option<String>,
    sha: Option<String>,
    id: Option<String>,
    step: &'static str,
}

impl Progress<'_> {
    /// Append a line under `status`. The row write refuses a move the
    /// transition table forbids: a run whose row another writer already
    /// closed (the stop endpoint, the stall sweep) stops here instead of
    /// rewriting a finished row.
    async fn log(&mut self, status: DeployStatus, text: &str) -> anyhow::Result<()> {
        let written = db::upsert_deploy(
            self.pool,
            self.id.as_deref(),
            self.app_id,
            self.environment_id.as_deref(),
            status,
            self.sha.as_deref(),
            text,
        )
        .await?;
        self.id = Some(written.id.clone());
        match written.outcome {
            crate::models::DeployWrite::Applied => Ok(()),
            crate::models::DeployWrite::Refused { current } => anyhow::bail!(
                "deploy row {} was closed as {} by another writer",
                written.id,
                current.as_str()
            ),
        }
    }

    /// Write the run's terminal line: `status` is `failed` for a step that
    /// failed and `cancelled` for a run the operator stopped. A row another
    /// writer already closed keeps its own story, so a refusal is not an
    /// error here.
    async fn close(&mut self, status: DeployStatus, text: &str) -> anyhow::Result<()> {
        let written = db::upsert_deploy(
            self.pool,
            self.id.as_deref(),
            self.app_id,
            self.environment_id.as_deref(),
            status,
            self.sha.as_deref(),
            text,
        )
        .await?;
        if !written.outcome.is_applied() {
            tracing::warn!(
                deploy_id = %written.id,
                step = self.step,
                "deploy row was already closed; keeping its terminal status"
            );
        }
        self.id = Some(written.id);
        Ok(())
    }

    /// The operator stop, checked at every phase boundary: a step that would
    /// activate (or start a fleet) never runs after the row was cancelled.
    fn check_cancel(&self) -> anyhow::Result<()> {
        if self.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            anyhow::bail!("{CANCELLED}");
        }
        Ok(())
    }

    /// Enter the point of no return, atomically with the stop check: either
    /// this commits (and every later stop answers 409) or the operator's stop
    /// won and the run must not activate. That compare-and-swap is what makes
    /// a 200 answer mean "the activation will not happen".
    fn commit_cancel(&self) -> anyhow::Result<()> {
        match &self.cancel {
            Some(token) if !token.commit() => anyhow::bail!("{CANCELLED}"),
            _ => Ok(()),
        }
    }

    /// Enter `step`, logged as `▸ step: detail`.
    async fn step(
        &mut self,
        step: &'static str,
        status: DeployStatus,
        detail: &str,
    ) -> anyhow::Result<()> {
        self.check_cancel()?;
        self.step = step;
        self.log(status, &format!("▸ {step}: {detail}\n")).await?;
        Ok(())
    }

    /// A step's output tail, for the log of a step that succeeded.
    async fn output(&mut self, out: &str) -> anyhow::Result<()> {
        self.check_cancel()?;
        let out = lifecycle::strip_ansi(out);
        let tail = lifecycle::tail_utf8(out.trim_end(), STEP_OUTPUT_TAIL);
        if tail.is_empty() {
            return Ok(());
        }
        self.log(DeployStatus::Building, &format!("{tail}\n"))
            .await?;
        Ok(())
    }

    /// Record `err` on the row and a one-line summary on the target (the app
    /// for production, the environment for a preview).
    async fn fail(&mut self, err: &anyhow::Error) -> anyhow::Result<()> {
        // A stopped run says why and nothing else: the step that was cut
        // short did not fail on its own.
        if self.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            // `close` writes the target too: `failed` on the chip; the stop is
            // the row's own one-line error (`Deploy::error`).
            self.close(DeployStatus::Cancelled, &format!("ERROR: {CANCELLED}\n"))
                .await?;
            return Ok(());
        }
        let owned = lifecycle::strip_ansi(&format!("{err:#}")).into_owned();
        let full = owned.trim_end();
        let summary = failure_summary(self.step, full);
        let detail = lifecycle::tail_utf8(full, FAILURE_TAIL);
        self.close(
            DeployStatus::Failed,
            &format!("ERROR: {summary}\n{detail}\n"),
        )
        .await?;
        // The transition into "automatic deploys paused" is the second
        // consecutive failure: the event the Deployments tab shows next to the
        // paused line (an explicit or later failure is not the transition).
        crate::host::auto_deploy::note_exhausted(
            self.pool,
            self.app_id,
            self.environment_id.as_deref(),
        )
        .await;
        Ok(())
    }
}

/// One bound over pulling and vetting every Dockerfile image of a deploy.
const PREPARE_IMAGES_TIMEOUT: Duration = Duration::from_secs(600);

/// Output kept per successful step, and for a failure: the deploy row keeps
/// a 64 KB tail, and earlier steps should survive a noisy failure.
const STEP_OUTPUT_TAIL: usize = 4 * 1024;

const FAILURE_TAIL: usize = 24 * 1024;

/// One line for the app panel: the failed step and the first line of its
/// output that names an error (the line after it for a heading like Vite's
/// `error during build:`), else the error's own first line.
fn failure_summary(step: &str, detail: &str) -> String {
    let lines: Vec<&str> = detail
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut pick = lines.first().copied().unwrap_or("");
    for (i, line) in lines.iter().enumerate().skip(1) {
        if !line.to_ascii_lowercase().contains("error") {
            continue;
        }
        pick = if line.ends_with(':') {
            lines.get(i + 1).copied().unwrap_or(line)
        } else {
            line
        };
        break;
    }
    let line: String = pick.chars().take(300).collect();
    format!("{step} failed: {line}")
}

/// A convert-step failure without its first line: the invocation carries the
/// whole converter script (`node --input-type=module -e <script>`), so the
/// message drops that line and keeps the step output. The V8 heap header
/// sits on line two (see `exec::node_heap_flag`), past the stripped line —
/// never strip deeper, or a convert-step heap abort reports a raw V8 dump.
fn convert_failure_detail(message: &str) -> String {
    let detail = message.split_once('\n').map_or(message, |(_, rest)| rest);
    format!("{CF_CONFIG}: {}", detail.trim())
}

/// Run one deploy under its generation fence: link the run's row, run the
/// stages, and flip the route only through the guarded activation. A stale
/// completion never routes. The fence is resolved before this runs (entered
/// for a legacy run, adopted for a driver attempt), so every skip decision
/// is behind it and the row already exists.
#[allow(clippy::too_many_arguments)] // same shared deps as deploy_app; a context struct would only obscure this one call site
async fn run_entered(
    pool: &SqlitePool,
    cfg: &Config,
    procs: &ProcMap,
    logs: &LogState,
    app: &App,
    target: &DeployTarget,
    object_key: &str,
    fetch_ref: &str,
    progress: &mut Progress<'_>,
    trigger: DeployTrigger,
    fence: super::target_fence::TargetFence,
) -> anyhow::Result<()> {
    // Link this run's v1 row to the attempt it drives, so the v2 log read
    // serves exactly this row. The driver pre-creates and links the row at
    // claim time; the legacy entry links here. Best-effort like the fence
    // close below: a missed link degrades the read, never the deploy.
    if let Some(deploy_id) = progress.id.clone() {
        if let Err(e) = record_attempt_deploy_id(
            pool,
            &fence.target_id,
            &fence.deployment_id,
            fence.generation,
            &deploy_id,
        )
        .await
        {
            tracing::warn!(
                slug = %fleet_label(app, target),
                error = %format!("{e:#}"),
                "deploy: attempt/deploy link write failed"
            );
        }
    }
    // The orphan sweep closes attempt rows no live run owns; every entered
    // run owns its attempt row from here on, so alias the run's token under
    // the attempt id (Auto and Adopted alike — a git-push, rollback or
    // environment deploy sits in its fence row through the heavy-gate wait,
    // the build and the staged migrate, far past the sweep budget). A Void
    // stop naming the attempt trips the same run; each guard only frees its
    // own token, and both release when this function returns. A run with no
    // token (its legacy row write failed) registers fresh under the attempt
    // so the sweep still sees a live owner instead of an orphan.
    let _release_attempt = match (&progress.id, &progress.cancel) {
        (Some(id), Some(_)) => {
            crate::host::cancel::CANCELS.alias(id, &fence.deployment_id);
            Some(crate::host::cancel::CANCELS.guard(&fence.deployment_id))
        }
        _ => {
            let _fresh = crate::host::cancel::CANCELS.register(&fence.deployment_id);
            Some(crate::host::cancel::CANCELS.guard(&fence.deployment_id))
        }
    };
    // Report this build to GitHub when the project's source is a bound
    // GitHub repository. Creation and completion run on a detached task with
    // their own timeout, so a GitHub error never fails or delays the build.
    let check_sha = progress.sha.clone().unwrap_or_default();
    let details_url = format!(
        "{}/api/v1/projects/{}/deployments/{}",
        cfg.public_api_origin(),
        app.id,
        fence.deployment_id
    );
    let mut build_check = super::check_runs::start(
        pool,
        cfg,
        &app.id,
        &check_sha,
        &fence.deployment_id,
        &details_url,
    )
    .await;
    let result = deploy_inner_stages(
        pool, cfg, procs, logs, app, target, object_key, fetch_ref, progress, trigger, &fence,
    )
    .await;
    let conclusion = super::check_runs::conclusion_for_result(&result);
    build_check.finish(conclusion);
    if let Err(e) = &result {
        // Close the attempt row so it never wedges in-flight; a fence write
        // must never mask the pipeline error it reports.
        let cancelled = format!("{e:#}").contains(CANCELLED);
        super::target_fence::fail(pool, &fence, cancelled, &format!("{e:#}")).await;
    }
    result
}

/// What the shared build stage produced: the exact inputs the deploy's
/// release/activation stages need, and the deploy root a build-only check
/// stops at. Split out of `deploy_inner_stages` verbatim so a build-only
/// run (`host::builds`) executes the same tenant sandbox, uid, cgroup leaf,
/// install/build/CI steps and deploy-root validation as a deploy — and so
/// the two cannot drift apart.
pub(crate) struct BuildStage {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub cache: std::path::PathBuf,
    pub cgroup: Option<std::path::PathBuf>,
    pub step_env: Vec<(String, String)>,
    /// The logical deploy root (inside `src_dir`); the caller canonicalizes
    /// and contains it before anything runner-owned reads it.
    pub deploy_root: std::path::PathBuf,
    pub generated: Option<generated_config::Plan>,
    pub required_secrets: Vec<String>,
    pub void_app: bool,
}

/// How a build run writes its progress. The deploy maps it onto its
/// `Progress` row; the build-only worker onto `project_build`.
#[async_trait::async_trait]
pub(crate) trait BuildLog: Send {
    async fn step(&mut self, step: &'static str, detail: &str) -> anyhow::Result<()>;
    async fn log(&mut self, text: &str) -> anyhow::Result<()>;
    async fn output(&mut self, out: &str) -> anyhow::Result<()>;
}

struct DeployBuildLog<'a, 'b>(&'a mut Progress<'b>);

#[async_trait::async_trait]
impl BuildLog for DeployBuildLog<'_, '_> {
    async fn step(&mut self, step: &'static str, detail: &str) -> anyhow::Result<()> {
        self.0.step(step, DeployStatus::Building, detail).await
    }

    async fn log(&mut self, text: &str) -> anyhow::Result<()> {
        self.0.log(DeployStatus::Building, text).await
    }

    async fn output(&mut self, out: &str) -> anyhow::Result<()> {
        self.0.output(out).await
    }
}

/// Upper bound on a plausible builder-stage measurement (24 h). A longer
/// monotonic elapsed is a clock anomaly, not a real build: the outcome is
/// unknown (omit), never a clamped understatement.
const MAX_BUILD_STAGE_MS: i64 = 24 * 60 * 60 * 1000;

/// One monotonic elapsed reading as persisted milliseconds. `None` (unknown)
/// only when the reading cannot be a real build duration; a measured
/// sub-millisecond stage is `0`, which is not the same as unknown.
fn measured_stage_ms(elapsed: Duration) -> Option<i64> {
    i64::try_from(elapsed.as_millis())
        .ok()
        .filter(|ms| *ms <= MAX_BUILD_STAGE_MS)
}

/// The tenant builder-stage stopwatch shared by a deploy and a build check.
/// It starts at the first tenant step — CI workflow, install, or a build
/// command — never at queue admission, the source fetch or sandbox setup,
/// and it is idempotent so a later step cannot reset the start.
#[derive(Default)]
pub(crate) struct BuildStageClock {
    started: Option<std::time::Instant>,
}

impl BuildStageClock {
    fn start(&mut self) {
        if self.started.is_none() {
            self.started = Some(std::time::Instant::now());
        }
    }

    /// The measured builder-stage duration, `None` until a tenant step ran.
    fn elapsed_ms(&self) -> Option<i64> {
        measured_stage_ms(self.started?.elapsed())
    }
}

/// The tenant builder steps a deploy and a build-only check share: the
/// Noite CI workflow, or the package manager install plus Wrangler/package
/// `build`. Returns whether the tree produced a build (CI ran or a build
/// command ran), which the caller uses to decide where the deploy root may
/// come from. The stopwatch covers exactly this work.
#[allow(clippy::too_many_arguments)] // run_build_stage's context, minus what this stage does not use
async fn run_builder_steps<L: BuildLog + ?Sized>(
    cfg: &Config,
    app_id: &str,
    src_dir: &Path,
    work: &Path,
    sb: &Sandbox<'_>,
    manager: Option<&package_manager::PackageManager>,
    package: Option<&serde_json::Value>,
    log: &mut L,
    clock: &mut BuildStageClock,
) -> anyhow::Result<bool> {
    let step_timeout = Duration::from_secs(cfg.build_timeout_s);
    // Noite CI (SPEC): a repo-root `noite.ci.yaml` runs the jobs in
    // containers and replaces the built-in install/build; the workflow must
    // leave a `dist/` for the deploy. A failure here runs no release or
    // activate, so the live version is untouched. The engine is the shared
    // `ryuz_workflow` crate (parsed here, integrated here); its events format
    // into the same log lines the deploy progress records.
    let mut ci_ran = false;
    if cfg.ci_enabled {
        match tokio::fs::read_to_string(src_dir.join(CI_CONFIG_NAME)).await {
            Ok(contents) => {
                let workflow = ryuz_workflow::parse(&contents)
                    .with_context(|| format!("{CI_CONFIG_NAME} is invalid"))?;
                log.step("ci", CI_CONFIG_NAME).await?;
                let cores = crate::host::memory::cores().max(1) as u64;
                // Effective budgets for this container: it is sized from
                // these whether or not cgroup containment is active (without
                // containment the cgroup globals stay unset, so the
                // globals-based flags would silently vanish here).
                let (ci_memory_mb, ci_cpu_cores) = ci_container_budgets(cfg.build_memory_mb, cores);
                let mut ci_env: Vec<(String, String)> = sb
                    .env
                    .iter()
                    .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                    .collect();
                // The runner's own V8 ceiling, like the built-in steps — but
                // RAM-only: CI containers run with `--memory-swap` equal to
                // `--memory`, so there is no swap allowance to extend into.
                // CI config (workflow/job/step) env applies over this default
                // downstream, so a step may still override it inside its own
                // memory-capped container; tenant `NODE_OPTIONS` rows are
                // dropped upstream, so this default is always the runner's.
                if let Some(flag) = exec::node_heap_flag_for(ci_memory_mb, 0) {
                    ci_env.push(("NODE_OPTIONS".to_string(), flag));
                }
                // The runner's own pnpm worker cap, like the heap ceiling
                // above (a CI step may likewise override it; tenant
                // `PNPM_MAX_WORKERS` rows are dropped upstream).
                if let Some(workers) = exec::pnpm_workers_flag_for(ci_memory_mb, ci_cpu_cores) {
                    ci_env.push(("PNPM_MAX_WORKERS".to_string(), workers));
                }
                let settings = ryuz_workflow::Settings {
                    docker_bin: cfg.ci_docker_bin.clone(),
                    default_image: cfg.ci_default_image.clone(),
                    allowed_images: cfg.ci_allowed_images.clone(),
                    network: cfg.ci_network.clone(),
                    memory_mb: ci_memory_mb,
                    cpus: ci_cpu_cores as f64,
                    uid: sb.uid.unwrap_or(0),
                    gid: sb.gid.unwrap_or(0),
                    cache_volume: Some(ci_cache_volume(cfg, app_id)),
                    env: ci_env,
                    container_prefix: "noite-ci".to_string(),
                    artifact_dir: Some("dist".to_string()),
                    platform: None,
                    pull: ryuz_workflow::PullPolicy::Missing,
                    max_parallel: 1,
                    run_timeout: None,
                };
                // The engine's events begin only after it validated the run
                // (settings, work dir, image allowlist) and started a job; the
                // first `StepStarted` is the first real workflow step, so a
                // pre-run rejection or a container that never starts stays
                // unknown instead of measuring orchestration as build time.
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, bool)>();
                let running =
                    ryuz_workflow::run_with_events(&settings, src_dir, &workflow, move |event| {
                        let step_started =
                            matches!(&event, ryuz_workflow::Event::StepStarted { .. });
                        if let Some(line) = ryuz_workflow::format_event(&event) {
                            let _ = tx.send((line, step_started));
                        }
                    });
                tokio::pin!(running);
                let outcome = loop {
                    tokio::select! {
                        Some((line, step_started)) = rx.recv() => {
                            if step_started {
                                clock.start();
                            }
                            log
                                .log(&format!("{line}\n"))
                                .await?;
                        }
                        result = &mut running => break result?,
                    }
                };
                while let Ok((line, step_started)) = rx.try_recv() {
                    if step_started {
                        clock.start();
                    }
                    log.log(&format!("{line}\n")).await?;
                }
                if !outcome.success() {
                    let failed = outcome
                        .jobs
                        .iter()
                        .filter(|job| !job.success())
                        .map(|job| job.name.as_str())
                        .collect::<Vec<_>>();
                    anyhow::bail!("{CI_CONFIG_NAME} failed: {}", failed.join(", "));
                }
                if outcome.artifact_path.is_none() {
                    anyhow::bail!("{CI_CONFIG_NAME} finished but produced no dist/ to deploy");
                }
                exec::check_work_quota(work, cfg.build_max_mb)?;
                ci_ran = true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("read noite.ci.yaml"),
        }
    }
    // CI's `dist/` is the build output: let the build-output selection rank it
    // above a root Wrangler config, exactly as a built-in build does.
    let mut built = ci_ran;
    if !ci_ran {
        let wrangler_build = wrangler_build(src_dir).await?;
        if let Some(pm) = manager {
            let (program, args) = pm.install();
            log.step("install", &format!("{} install ({})", pm.name, pm.reason))
                .await?;
            clock.start();
            let out = exec::run_sandboxed(program, &args, src_dir, sb, step_timeout).await?;
            log.output(&out).await?;
            exec::check_work_quota(work, cfg.build_max_mb)?;
        }
        // Wrangler's own custom build (`build.command`, run from `build.cwd`)
        // wins over the package `build` script, as it does for `wrangler deploy`.
        if let Some(build) = &wrangler_build {
            log.step("build", &build.command).await?;
            let cwd = src_dir.join(&build.cwd);
            clock.start();
            let out =
                exec::run_sandboxed("sh", &["-c", &build.command], &cwd, sb, step_timeout).await?;
            log.output(&out).await?;
            built = true;
        } else if let Some(pm) = manager.filter(|_| package.is_some_and(has_build_script)) {
            let (program, args) = pm.run("build");
            log.step("build", &format!("{} run build", pm.name)).await?;
            clock.start();
            let out = exec::run_sandboxed(program, &args, src_dir, sb, step_timeout).await?;
            log.output(&out).await?;
            built = true;
        }
        if built {
            exec::check_work_quota(work, cfg.build_max_mb)?;
        }
    }
    Ok(built)
}

/// Resolve, sandbox and build one worktree up to the deploy root. Runs the
/// tenant env resolution, the tenancy/uid gate, the capped build cgroup,
/// the persistent build cache, install/`build`/Noite CI/`cf` conversion and
/// the build-output/config resolution — exactly the stages a deploy runs
/// before its release command. Stops there: no release, no D1 migration,
/// no `cello deploy`, no activation, no fleet.
///
/// `stage_ms` receives the measured tenant builder stage (monotonic
/// install/build/CI milliseconds) only when one of those steps actually ran:
/// `None` for a run rejected or failed before the first step, a tree with
/// nothing to build, or a call whose future was cut mid-stage. The caller
/// persists it; the value never includes queue wait, fetching or activation.
#[allow(clippy::too_many_arguments)] // the deploy's own context; a struct would only obscure it
pub(crate) async fn run_build_stage<L: BuildLog + ?Sized>(
    pool: &SqlitePool,
    cfg: &Config,
    app: &App,
    target: &DeployTarget,
    work: &Path,
    src_dir: &Path,
    log: &mut L,
    stage_ms: &mut Option<i64>,
) -> anyhow::Result<BuildStage> {
    let tenant = match target.environment() {
        Some(env) => {
            crate::service::env::environment_tenant_env_resolved(
                pool,
                cfg.master_key.as_ref(),
                &env.id,
            )
            .await?
        }
        None => {
            crate::service::env::tenant_env_resolved_parts(pool, cfg.master_key.as_ref(), &app.id)
                .await?
        }
    };
    let tenant_refs: Vec<(&str, &str)> = tenant
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    // Tenancy gate (SPEC, Tenancy mode): multi/hosted-tenant builds require the
    // uid drop. Without CAP_SETUID/CAP_SETGID the runner refuses builds rather
    // than running tenant scripts as itself with platform secrets in reach.
    let enforcing = cfg.tenancy.enforces_isolation();
    let hosted = cfg.tenancy.is_hosted();
    if enforcing && !hosted && cfg.build_uid_base.is_none() {
        anyhow::bail!(
            "build sandbox unavailable (RUNNER_BUILD_UID_BASE=none); refusing build in multi-tenant mode"
        );
    }
    if hosted && cfg.app_uid_base.is_none() {
        anyhow::bail!(
            "build sandbox unavailable (RUNNER_APP_UID_BASE=none); refusing build in hosted mode"
        );
    }
    // One uid per app (multi: `db::ensure_app_build_uid`; hosted: the
    // project's own `db::ensure_app_uid`, shared with its fleets): builds of
    // two different apps never share an identity, so neither can read the
    // other's worktree or cache. gid mirrors the uid (a group per app).
    let build_uid = if hosted {
        db::alloc::ensure_app_uid(pool, cfg.app_uid_base, cfg.app_uid_range, &app.id).await?
    } else {
        db::alloc::ensure_app_build_uid(pool, cfg.build_uid_base, cfg.build_uid_range, &app.id)
            .await?
    };
    let sandbox_ok = match build_uid {
        Some(u) => exec::can_drop_uid(u, u),
        None => false,
    };
    if enforcing && build_uid.is_none() {
        anyhow::bail!(
            "build sandbox unavailable (no per-app build uid); refusing build in multi-tenant mode"
        );
    }
    if enforcing && !sandbox_ok {
        anyhow::bail!(
            "build sandbox unavailable (no CAP_SETUID/SETGID for build uid); refusing build in multi-tenant mode"
        );
    }
    let sandbox_id = build_uid.filter(|_| sandbox_ok);

    // The package manager (package_manager.rs). An unpinned project's spec
    // goes beside the tree, not in it, and is written before the handover
    // below so the build uid can read it.
    let package = read_package_json(src_dir).await?;
    let manager = package
        .as_ref()
        .map(|p| package_manager::detect(src_dir, p));
    let spec_path = work.join("package-manager.json");
    let spec_env = match manager
        .as_ref()
        .and_then(package_manager::PackageManager::spec_file)
    {
        Some(spec) => {
            tokio::fs::write(&spec_path, spec).await?;
            Some(spec_path.to_string_lossy().into_owned())
        }
        None => None,
    };
    let mut step_env = tenant_refs.clone();
    if let Some(path) = &spec_env {
        step_env.push(("JUP_SPEC_FILE", path.as_str()));
    }

    // Hand the worktree to the app's build uid before tenant scripts run;
    // 0700 (the runner's umask) means no other app's uid can read into it.
    if let Some(uid) = sandbox_id {
        if !exec::lchown_tree(work, uid, uid) {
            tracing::warn!(slug = %app.slug, "chown worktree to build uid failed; continuing (needs CAP_CHOWN)");
        }
    }
    // T5.1: persistent per-app build cache (bun, jup's package managers, and
    // HOME for npm/pnpm/Yarn; exec::base_env). Created root-owned (umask 077,
    // so the fleet uid can never read it) and handed to the build uid exactly
    // like the worktree. It outlives the per-deploy worktree wiped below.
    let cache = exec::build_cache_dir(cfg, &app.slug);
    tokio::fs::create_dir_all(&cache).await?;
    // Bundled npm/pnpm (SPEC, Package managers): seed the app's JUP_HOME from
    // the image's read-only store before the handover below, so the install
    // step runs the bundled release with no registry request. A missing seed
    // (dev, old image) only warns: jup then downloads the release. The copy
    // is tens of MB of blocking file I/O, so it runs off the async workers.
    if let Some((name, version)) = manager
        .as_ref()
        .and_then(package_manager::PackageManager::bundled)
    {
        let (seed_cache, seed_name, seed_version) =
            (cache.clone(), name.to_string(), version.to_string());
        let seeded = tokio::task::spawn_blocking(move || {
            exec::seed_bundled_manager(
                Path::new(exec::BUNDLED_SEED_DIR),
                &seed_cache,
                &seed_name,
                &seed_version,
            )
        })
        .await
        .unwrap_or(false);
        if !seeded {
            tracing::warn!(slug = %app.slug, name, version, "bundled manager seed missing; jup will download the release");
        }
    }
    #[cfg(unix)]
    if let Some(parent) = cache.parent() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755));
    }
    if let Some(uid) = sandbox_id {
        if !exec::lchown_tree(&cache, uid, uid) {
            tracing::warn!(slug = %app.slug, "chown build cache to build uid failed; continuing (needs CAP_CHOWN)");
        }
    }
    // One capped leaf per deploy key (production and each preview have
    // their own): the install, build and release steps enter it before the
    // build uid drops. `None` when the install has no cgroup containment, in
    // which case the step runs uncapped, exactly as before.
    let build_cgroup = crate::host::cgroups::build_leaf_for(
        &fleet_label(app, target),
        cfg.build_memory_mb,
        cfg.build_swap_mb,
    )
    .with_context(|| "prepare the build cgroup")?;
    let sb = Sandbox {
        uid: sandbox_id,
        gid: sandbox_id,
        env: &step_env,
        cache: Some(&cache),
        cgroup: build_cgroup.as_deref(),
    };

    exec::check_work_quota(work, cfg.build_max_mb)?;
    // The tenant builder stage is the only time this run measures: install,
    // the CI workflow, and the build command, starting at the first of them.
    // Queue wait, source fetch and sandbox setup happened above; everything
    // after this call (deploy-root validation, migrations, release,
    // activation) stays out.
    let mut clock = BuildStageClock::default();
    let builder = run_builder_steps(
        cfg,
        &app.id,
        src_dir,
        work,
        &sb,
        manager.as_ref(),
        package.as_ref(),
        log,
        &mut clock,
    )
    .await;
    // Capture the measurement *before* propagating a failure: a builder that
    // ran and then failed consumed exactly this much machine time.
    *stage_ms = clock.elapsed_ms();
    let built = builder?;

    // `cf` CLI apps declare the Worker in cloudflare.config.ts; generate the
    // wrangler.json Cello deploys, unless the tree or the build has one.
    if tokio::fs::try_exists(src_dir.join(CF_CONFIG)).await?
        && !has_wrangler_config(src_dir).await?
    {
        log.step("convert", &format!("{CF_CONFIG} → wrangler.json"))
            .await?;
        exec::run_sandboxed(
            "node",
            &["--input-type=module", "-e", CF_CONFIG_CONVERTER, CF_CONFIG],
            src_dir,
            &sb,
            Duration::from_secs(60),
        )
        .await
        .map_err(|e| anyhow::anyhow!("{}", convert_failure_detail(&e.to_string())))?;
    }

    // What the build produced outranks the source config (build_output.rs).
    let built_root = if built {
        build_output::built_deploy_root(src_dir)?
    } else {
        None
    };
    // No config anywhere: generate one from what the build left
    // (generated_config.rs). Decided now, so a tree with nothing to deploy
    // fails before its release command; written only once the tree is the
    // runner's again, below.
    let mut generated = None;
    // Void's required secrets, captured before the build-output rewrite
    // dropped the key Cello refuses: checked against settings below.
    let required_secrets = built_root
        .as_ref()
        .map(|built| built.required_secrets.clone())
        .unwrap_or_default();
    // The Void gate for the runner-owned injections below: only a root from
    // Void's own build output gets identity vars, provisioned secrets and
    // the `ISR_CACHE` namespace.
    let void_app = void_deploy::is_void_build(built_root.as_ref());
    let deploy_root = match built_root {
        Some(built) => {
            log.log(&format!("config: {}\n", built.note)).await?;
            built.dir
        }
        None => match find_deploy_root(src_dir).await? {
            Some(root) => root,
            None => {
                log.step("generate", "no Wrangler config: generating one")
                    .await?;
                let plan = generated_config::plan(src_dir, package.as_ref())?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "nothing to deploy: no Wrangler config, no index.html in dist/, build/ or \
                         out/, and no package.json main exporting a fetch handler"
                    )
                })?;
                log.log(&format!("config: {}\n", plan.note())).await?;
                generated = Some(plan);
                src_dir.to_path_buf()
            }
        },
    };

    Ok(BuildStage {
        uid: sandbox_id,
        gid: sandbox_id,
        cache,
        cgroup: build_cgroup,
        step_env: step_env
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        deploy_root,
        generated,
        required_secrets,
        void_app,
    })
}

#[allow(clippy::too_many_arguments)] // the deploy_app deps plus the trigger; same rationale as deploy_app
async fn deploy_inner_stages(
    pool: &SqlitePool,
    cfg: &Config,
    procs: &ProcMap,
    logs: &LogState,
    app: &App,
    target: &DeployTarget,
    object_key: &str,
    fetch_ref: &str,
    progress: &mut Progress<'_>,
    trigger: DeployTrigger,
    fence: &super::target_fence::TargetFence,
) -> anyhow::Result<()> {
    // Heavy jobs share one bounded pool (stack spec §9.2: builds, CI and Replay
    // cannot stack and OOM production). The permit covers the whole deploy,
    // so S3 upload and migrations never overlap with another app's build
    // either — and a queued production deploy jumps ahead of queued
    // previews instead of waiting behind them.
    let gate = heavy_gate(cfg);
    if gate.available() == 0 {
        tracing::info!(app = %app.slug, "waiting for a heavy-job slot");
    }
    let _slot = gate
        .acquire(HeavyPriority::for_deploy(target, trigger))
        .await;
    let fleet = fleet_label(app, target);
    let commit_sha = progress
        .sha
        .clone()
        .or_else(|| {
            let re = regex::Regex::new(r"(?i)/([0-9a-f]{7,40})\.bundle$").ok()?;
            re.captures(object_key)
                .and_then(|c| c.get(1).map(|m| m.as_str().to_lowercase()))
        })
        .ok_or_else(|| anyhow::anyhow!("could not parse commit sha from {object_key}"))?;
    progress.sha = Some(commit_sha.clone());

    // Dedupe: webhook + tip-poll can both fire; claim serializes, re-read sha.
    // An explicit deploy of the live sha is a rebuild and runs. Production
    // dedupes against `app.last_deploy_sha`; an environment against its own,
    // so a preview can never make production skip (or the reverse). The tip
    // skip itself is decided in `run_pipeline` before the row exists.
    let production_bucket = match target {
        DeployTarget::Production => {
            let Some(fresh) = db::get_app(pool, &app.id).await? else {
                anyhow::bail!("app {} gone before deploy (deleted?)", app.id);
            };
            Some(fresh.fleet_bucket)
        }
        DeployTarget::Environment(env) => match db::get_environment(pool, &env.id).await? {
            Some(_) => None,
            None => anyhow::bail!("environment {} gone before deploy", env.id),
        },
    };
    // An environment deploy writes its own bucket; production keeps the app's
    // (re-read above so a concurrent rename cannot leave us writing the old
    // prefix).
    let bucket = match production_bucket {
        Some(bucket) => bucket,
        None => target.bucket(app),
    };

    let root = exec::work_root(cfg);
    // A clock before the epoch (operator-set time) must not panic the deploy
    // task: fall back to zero instead of unwrapping.
    let work = root.join("builds").join(&app.slug).join(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .to_string(),
    );
    tokio::fs::create_dir_all(&work).await?;
    // builds/<slug>/ is created private (umask 077); the app's build uid must
    // be able to reach its worktree through it, and bun lists parent
    // directories to resolve a project (see isolation::harden_data_dir).
    #[cfg(unix)]
    if let Some(slug_dir) = work.parent() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(slug_dir, std::fs::Permissions::from_mode(0o755));
    }

    progress
        .step(
            "fetch",
            DeployStatus::Building,
            &format!(
                "{} via {} (work={})",
                cfg.s3_uri(object_key),
                cfg.s3_endpoint,
                work.display()
            ),
        )
        .await?;

    // T5.2: the bare mirror (`repos/<slug>.git`, same one the source preview
    // reads) already has this sha on a warm app — fetch from it instead of
    // re-downloading the full bundle from S3. The mirror only ever gains the
    // shas deploys fetched, so `cat-file -e` is the whole check.
    let bare = exec::work_root(cfg)
        .join("repos")
        .join(format!("{}.git", app.slug));
    let mirror_warm = bare.join("HEAD").exists()
        && exec::run_cmd(
            "git",
            &[
                &format!("--git-dir={}", bare.display()),
                "cat-file",
                "-e",
                &commit_sha,
            ],
            Some(&work),
            &[],
            Duration::from_secs(30),
        )
        .await
        .is_ok();
    let bundle_path = work.join(format!("{commit_sha}.bundle"));
    let fetch_from = if mirror_warm {
        tracing::info!(slug = %app.slug, sha = %&commit_sha[..12.min(commit_sha.len())], "mirror warm; skipping bundle download");
        progress
            .log(
                DeployStatus::Building,
                &format!(
                    "mirror warm ({}); skipping bundle download\n",
                    &commit_sha[..12.min(commit_sha.len())]
                ),
            )
            .await?;
        bare.clone()
    } else {
        let uri = cfg.s3_uri(object_key);
        s3::s3_cp_download(cfg, &uri, &bundle_path).await?;
        let bytes = tokio::fs::metadata(&bundle_path).await?.len();
        progress
            .log(
                DeployStatus::Building,
                &format!(
                    "downloaded {bytes} bytes · {}\n",
                    &commit_sha[..12.min(commit_sha.len())]
                ),
            )
            .await?;
        bundle_path.clone()
    };

    let src_dir = materialize_bundle(cfg, app, &work, &fetch_from, &commit_sha, fetch_ref).await?;
    // Tenant env (`.dev.vars` model): build + release see the same vars the
    // fleet gets at spawn. Reserved platform names filtered in db (now
    // including RUNNER_*/NOITE_*/BETTER_AUTH_*/CADDY_*/LD_*/NODE_OPTIONS/BUN_*).
    // A preview never inherits the app's variables (stack spec §4.2): the
    // fleet, the build and the release command see only its own overrides.
    // Sealed values unseal here (stack spec §4.8): the resolved path fails
    // the deploy on any unseal or list failure, never ships a missing or
    // empty secret.
    let mut stage_ms = None;
    let staged_res = run_build_stage(
        pool,
        cfg,
        app,
        target,
        work.as_path(),
        src_dir.as_path(),
        &mut DeployBuildLog(progress),
        &mut stage_ms,
    )
    .await;
    // Persist the measured builder stage before a failure can propagate: a
    // builder that ran and failed consumed exactly this much machine time. A
    // persist failure must not mask the build outcome, so it only warns and
    // leaves the row's NULL (unknown) in place.
    if let (Some(id), Some(ms)) = (progress.id.as_deref(), stage_ms) {
        if let Err(e) = db::set_deploy_build_stage_ms(pool, id, ms).await {
            tracing::warn!(
                deploy_id = %id,
                error = %format!("{e:#}"),
                "deploy: build-stage measurement not persisted"
            );
        }
    }
    let staged = staged_res?;
    let BuildStage {
        uid: build_uid,
        gid: build_gid,
        cache,
        cgroup,
        step_env,
        deploy_root,
        generated,
        required_secrets,
        void_app,
    } = staged;
    // The sandbox view the release stage below borrows: the owned step env
    // outlives this block exactly as the original `tenant_refs` did.
    let step_env_refs: Vec<(&str, &str)> = step_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let sb = Sandbox {
        uid: build_uid,
        gid: build_gid,
        env: &step_env_refs,
        cache: Some(&cache),
        cgroup: cgroup.as_deref(),
    };

    if db::get_app(pool, &app.id).await?.is_none() {
        anyhow::bail!("app {} deleted during build; aborting cello deploy", app.id);
    }

    // One-shot release command (`"release": "bun run db:migrate"` in the
    // tenant wrangler config), run once after build, before `cello deploy`.
    // Failure aborts: the old release keeps serving. 10 min hard timeout.
    // Release must not see root keys (SPEC, Build and release sandbox): in multi it gets the scoped
    // credential or is disabled with a clear log line; single keeps root.
    if let Some(release) = release_cmd(&src_dir).await {
        // The scope whose key the release holds: the environment's own
        // prefix for a preview deploy, the app's for production.
        let scope = match target.environment() {
            Some(env) => credentials::Scope::environment(env),
            None => credentials::Scope::app(app),
        };
        progress
            .step("release", DeployStatus::Building, &release)
            .await?;
        let scoped = credentials::tenant_process_credentials(pool, cfg, &scope)
            .await
            .ok()
            .flatten();
        if scoped.is_none() {
            progress
                .log(
                    DeployStatus::Building,
                    "release skipped: multi-tenant mode runs release commands only with scoped bucket credentials (SPEC, Scoped credentials)\n",
                )
                .await?;
        } else {
            let mut owned: Vec<(String, String)> = Vec::new();
            if let Some(s) = scoped {
                owned.push(("AWS_ACCESS_KEY_ID".into(), s.access_key));
                owned.push(("AWS_SECRET_ACCESS_KEY".into(), s.secret_key));
                if let Some(token) = s.session_token {
                    owned.push(("AWS_SESSION_TOKEN".into(), token));
                }
                owned.push(("AWS_REGION".into(), cfg.aws_region.clone()));
                owned.push(("AWS_DEFAULT_REGION".into(), cfg.aws_region.clone()));
                owned.push(("AWS_EC2_METADATA_DISABLED".into(), "true".into()));
            }
            owned.push(("S3_ENDPOINT".into(), cfg.s3_endpoint.clone()));
            owned.push(("NOITE_S3_BUCKET".into(), cfg.s3_bucket.clone()));
            // The prefix this deploy owns: production's fleet bucket, or the
            // environment's own — a release command must never touch the
            // other.
            let prefix = match target.environment() {
                Some(env) => format!("envs/{}/{}", app.slug, env.label),
                None => format!("fleets/{}", app.slug),
            };
            owned.push(("NOITE_APP_PREFIX".into(), prefix));
            let mut cmd_env: Vec<(&str, &str)> = owned
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            cmd_env.extend(step_env_refs.iter().copied());
            let sb_release = Sandbox {
                uid: sb.uid,
                gid: sb.gid,
                env: &cmd_env,
                cache: sb.cache,
                cgroup: sb.cgroup,
            };
            let out = exec::run_sandboxed(
                "sh",
                &["-c", &release],
                &src_dir,
                &sb_release,
                Duration::from_secs(600),
            )
            .await?;
            progress.output(&out).await?;
        }
    }

    // Tenant steps are over: take the tree back from the build uid, so
    // nothing it left behind can change the bundle `cello deploy` uploads.
    #[cfg(unix)]
    if sb.uid.is_some() {
        // SAFETY: geteuid/getegid cannot fail.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        if !exec::lchown_tree(&work, uid, gid) {
            anyhow::bail!(
                "could not take the worktree back from the build uid; refusing to deploy it"
            );
        }
    }
    // Only now, with no tenant process left to swap it, is the deploy root
    // final: `cello deploy` runs as the runner, so neither the root nor its
    // config may lead out of the worktree (a `dist` symlink into /data would
    // otherwise ship platform files into the tenant's bucket).
    let src_dir = src_dir.canonicalize()?;
    if let Some(plan) = &generated {
        generated_config::write(&src_dir, &app.slug, plan)?;
    }
    let deploy_root = contained_deploy_root(&src_dir, &deploy_root)?;
    // Hosted deploy admission: refuse more distinct D1 identities than the
    // usage sampler reads (same canonical parser), so a tenant cannot stay
    // unmetered by declaring 17 databases. Standalone/personal installs keep
    // their existing behaviour.
    tenant_d1::enforce_hosted_d1_identity_cap(cfg, &deploy_root)?;
    // `release` and `build` are keys the runner consumes: cello deploy
    // refuses any config key it does not know, so drop them once they ran.
    // Cloudflare-only keys Cello refuses are translated away too, and named
    // in the log: a Worker binding by the same name reads as missing.
    let (mut dropped, mut rules_added) =
        strip_runner_keys_checked(&deploy_root, &cfg.accepted_config_keys).await?;
    if deploy_root != src_dir {
        let (more, added) = strip_runner_keys_checked(&src_dir, &cfg.accepted_config_keys).await?;
        dropped.extend(more);
        rules_added |= added;
    }
    dropped.sort();
    dropped.dedup();
    if !dropped.is_empty() {
        progress
            .log(
                DeployStatus::Building,
                &format!(
                    "config: ignoring Cloudflare-only keys cello does not support: {}\n",
                    dropped.join(", ")
                ),
            )
            .await?;
    }
    if rules_added {
        progress
            .log(
                DeployStatus::Building,
                "config: adding Wrangler's default module rules (the config names none)\n",
            )
            .await?;
    }
    // A native wrangler-style app that declares Cello's `ai` or
    // `send_email` bindings gets the same cohosted proxy script as a Void
    // app (Cello resolves each binding's `service` target within the fleet).
    let proxies_runtime = void_app || config_uses_void_proxy(&deploy_root)?;
    // The version metadata binding's values come from the host: the
    // deployment id this attempt serves and its RFC 3339 creation time.
    let deployment_created_at = get_deployment(pool, &fence.deployment_id)
        .await?
        .map(|row| row.created_at)
        .unwrap_or_else(crate::models::now_iso);
    fill_version_metadata(&deploy_root, &fence.deployment_id, &deployment_created_at)?;
    // Artifact built and checks passed: the candidate stages next. A newer
    // generation that won the target while the build ran stops this run
    // before it stages anything, instead of burning the heavy slot further.
    // Required-checks gate (stack spec §8.1, branch protection on the runner):
    // only the runner's recorded pass for this exact SHA under the current
    // policy promotes the candidate. A failed or stale check fails the
    // deploy here — before staging, migrating, or activating — so the live
    // version is untouched.
    match crate::workflows::checks::promotion_allowed(pool, &app.id, &commit_sha).await {
        Ok(verdict) if verdict.is_allowed() => {}
        Ok(verdict) => {
            let detail = format!(
                "required checks not satisfied for {}: {}",
                commit_sha,
                verdict.missing().join(", ")
            );
            progress
                .log(DeployStatus::Building, &format!("{detail}\n"))
                .await?;
            super::target_fence::fail(pool, fence, false, &detail).await;
            anyhow::bail!("{detail}");
        }
        Err(e) => {
            let detail = format!("required-checks gate unavailable: {e}");
            super::target_fence::fail(pool, fence, false, &detail).await;
            anyhow::bail!("{detail}");
        }
    }
    // Publish gate (stack spec §4.6): the instance-configured hook (Outer
    // moderation/quota) is consulted synchronously after the build and
    // before anything stages. A refusal fails the deploy here — like the
    // required-checks gate above, the live version is untouched. Unset
    // means no hook: the consultation is a no-op. Hosted tenancy sends
    // the complete manifest and fails closed over its caps (the error
    // below propagates before staging); other tenancies keep the
    // sampled manifest.
    if super::publish_gate::is_configured(cfg) {
        let manifest = if super::publish_gate::uses_complete_manifest(cfg) {
            super::publish_gate::build_complete_text_manifest(&deploy_root)
        } else {
            super::publish_gate::build_text_manifest(&deploy_root)
        }
        .map_err(|e| anyhow::anyhow!("publish-gate manifest failed: {e:#}"))?;
        let target_label = match target.environment() {
            Some(env) => env.id.clone(),
            None => "production".to_string(),
        };
        let request = super::publish_gate::GateRequest {
            deploy_id: fence.deployment_id.clone(),
            project_id: app.id.clone(),
            slug: app.slug.clone(),
            sha: commit_sha.clone(),
            target: target_label,
            files: manifest.files,
            text: manifest.text,
        };
        let verdict = super::publish_gate::consult(cfg, &request).await;
        super::publish_gate::audit_gate(
            pool,
            &app.id,
            target.environment_id(),
            Some(&commit_sha),
            &verdict,
        )
        .await;
        if !verdict.log_line.is_empty() {
            progress
                .log(DeployStatus::Building, &format!("{}\n", verdict.log_line))
                .await?;
        }
        if !verdict.proceed {
            let detail = format!("publish gate refused the deploy ({})", verdict.decision);
            super::target_fence::fail(pool, fence, false, &detail).await;
            anyhow::bail!("{detail}");
        }
    }
    if !super::target_fence::step(pool, fence, TargetDeployStatus::Checking).await? {
        anyhow::bail!("deploy superseded: a newer generation won the target; not staging");
    }
    progress
        .step(
            "deploy",
            DeployStatus::Deploying,
            &format!("cello deploy → {bucket}"),
        )
        .await?;

    // Managed Void sandbox (SPEC, Void sandbox controller): a Void app
    // whose built config carries a `durable_object`-policy containers
    // entry gets a controller cohosted in its fleet. The entry moves out
    // of the app config now — the merges below never touch `containers`,
    // so stripping first changes nothing they see — and the held entry
    // stages the controller after the merges. Detected once, here: the
    // required-secrets check, the runner-owned merge and the staging all
    // key on this one value.
    let sandbox_entry = if void_app {
        void_sandbox::take_sandbox_entry(&deploy_root)?
    } else {
        None
    };
    let has_sandbox = sandbox_entry.is_some();

    // Settings → Worker `vars` (SPEC, Tenant env): the app's settings, or the
    // environment's overrides over them, become the deployed config's `vars`
    // (a setting wins over the config's own value), so Worker code reads them
    // as `env.NAME`. Reserved platform names and required secrets with no
    // value fail the deploy here, before `cello deploy`, naming the variables
    // — never their values — in the log.
    let settings_label = match target.environment() {
        Some(_) => "Settings → Environment or this environment's Variable overrides",
        None => "Settings → Environment",
    };
    // A Void app's `BETTER_AUTH_SECRET` provisions before the load: minted
    // once per fleet (the app row for production, the environment's own
    // override row for a preview — a preview deploy never writes the app
    // row), unless a value already exists, so it flows through the ordinary
    // settings load into the merge below like a setting. Gated on Void, not
    // on the name's presence in `secrets.required`: Void's auth signal is
    // build-time source inference (`manifest.auth`), which plain builds do
    // not repeat into `required` (only `VOID_CLOUDFLARE_DEPLOY_BUILD=1`
    // does), while the auth middleware fails every request without the
    // secret — so an unread extra var on a non-auth app beats a broken auth
    // app.
    if void_app {
        let environment_id = target.environment().map(|env| env.id.as_str());
        if void_deploy::ensure_auth_secret(pool, &app.id, environment_id).await? {
            let provisioned_label = match target.environment() {
                Some(_) => "this environment's Variable overrides",
                None => "Settings → Environment",
            };
            progress
                .log(
                    DeployStatus::Deploying,
                    &format!(
                        "worker vars: no BETTER_AUTH_SECRET setting, so one was generated and stored in {} (set your own value there to replace it)\n",
                        provisioned_label
                    ),
                )
                .await?;
        }
    }
    // Sealed values unseal here too (stack spec §4.8): fail-closed like the
    // process-env path above.
    let worker_settings = match target.environment() {
        Some(env) => crate::service::env::environment_worker_settings_resolved(
            pool,
            cfg.master_key.as_ref(),
            &env.id,
        )
        .await
        .context("read the environment's settings for the Worker")?,
        None => crate::service::env::worker_settings_resolved_parts(
            pool,
            cfg.master_key.as_ref(),
            &app.id,
        )
        .await
        .context("read the app's settings for the Worker")?,
    };
    worker_vars::check_required(
        &required_secrets,
        &worker_settings,
        &worker_vars::provisioned_names(void_app, cfg.void_proxy.email_enabled(), has_sandbox),
        settings_label,
    )?;
    // Proxy-only settings (Void apps): the three credential names split
    // out for the proxy render before the app merges — they are refused
    // as app Worker vars, so the merges must never see them. The
    // required check above already ran on the full list; anything else
    // `VOID_PROXY_*` stays in the remainder and fails its merge loudly.
    let (proxy_settings, worker_settings) = if proxies_runtime {
        void_proxy::split_proxy_settings(worker_settings)
    } else {
        (void_proxy::ProxySettings::default(), worker_settings)
    };
    if let Some(stats) =
        worker_vars::merge_deploy_root(&deploy_root, &worker_settings, settings_label)?
    {
        if stats.merged > 0 {
            progress
                .log(DeployStatus::Deploying, &stats.log_line())
                .await?;
        }
    }
    // Runner-owned Void entries (SPEC, Deploy pipeline): identity vars,
    // runner-owned `services` and the `ISR_CACHE` namespace, merged into
    // the same config file the settings merge just wrote. Void apps only.
    // Native apps that declare `ai`/`send_email` get the cohosted proxy
    // token for the proxy script itself, never identity vars, `ISR_CACHE`
    // or the `__VOID_PROXY` binding in their own config. The ensured token
    // rides along so the proxy render below reuses this deploy's value
    // instead of re-reading the row (a rotation landing between the two
    // would split app and proxy).
    let (void_proxy_token, proxy_runtime_log) = prepare_proxy_runtime(
        pool,
        app,
        target.environment(),
        target.environment_id(),
        &deploy_root,
        &worker_settings,
        cfg.void_proxy
            .email_enabled()
            .then_some(cfg.void_proxy.email_domain.as_str()),
        settings_label,
        has_sandbox,
        void_app,
        proxies_runtime,
    )
    .await?;
    if let Some(line) = proxy_runtime_log {
        progress.log(DeployStatus::Deploying, &line).await?;
    }

    // The sandbox controller stages after the merges (SPEC, Void sandbox
    // controller): protocol check, bundle load, admission name, and the
    // mapped entry written to a staging dir. Only for a merged root: a
    // TOML-only root stages nothing (Cello refuses it, as before).
    //
    // Stock-CLI upload trees carry no `package.json`, so the bundle's
    // `void`-major check cannot run on them: an upload-staged tree was
    // laid from a manifest the deploy boundary already validated
    // (protocol, image, admission), which is the upload path's
    // compatibility evidence. The flag names this deploy's fetch shape —
    // an `refs/noite/uploads/` ref only ever stages validated uploads —
    // never the app's persistent project marker, so a git-built tree (one
    // with a `package.json`) keeps the spec check wherever it comes from.
    let from_validated_manifest = crate::api::void_platform::drive::is_upload_ref(fetch_ref);
    let staged_sandbox = match (&void_proxy_token, sandbox_entry) {
        (Some(_), Some(entry)) => {
            let staged = void_sandbox::StagedSandbox::stage(
                pool,
                &app.id,
                target.environment_id(),
                &void_sandbox::StageInputs {
                    entry,
                    app_root: &deploy_root,
                    src_dir: &src_dir,
                    bundle_dir: Path::new(&cfg.void_sandbox_bundle_dir),
                    max_concurrent: cfg.void_sandbox_max_concurrent,
                    from_validated_manifest,
                },
            )
            .await?;
            progress
                .log(DeployStatus::Deploying, &staged.log_line())
                .await?;
            Some(staged)
        }
        _ => None,
    };

    // Cello pulls container images for linux/amd64 unless told otherwise;
    // pin the pull to the nodes' own arch so arm64 installs pull native
    // images. Without containers Cello never reads it.
    let container_platform = format!("linux/{}", go_arch(std::env::consts::ARCH));
    // Sandbox containers (SPEC, Tenant isolation): refuse what tenants must
    // not deploy before Cello sees it, normalize Void's shape, and prepare
    // each Dockerfile (checked to run nothing, its images vetted and
    // pinned). A config that declares containers also stretches the
    // timeout over a first image pull. The staged controller entry plans
    // through the same step (its `NOITE_SANDBOX` gate refuses a sandbox app
    // on an install with containers off), with an unpinned registry ref
    // refused before anything prepares.
    let mut app_plan = build_output::plan_containers(&deploy_root, cfg.sandbox_disabled)?;
    let mut sandbox_plan = match &staged_sandbox {
        None => None,
        Some(staged) => build_output::plan_containers(staged.dir(), cfg.sandbox_disabled)
            .with_context(|| "the managed sandbox containers entry")?,
    };
    if let Some(plan) = &sandbox_plan {
        void_sandbox::check_registry_pin(plan)?;
    }
    // The pinned Dockerfile behind the staged entry, if it builds from
    // one: the render hashes it beside its build context.
    let mut sandbox_pinned: Option<(crate::host::container_image::Request, PathBuf)> = None;
    if app_plan.is_some() || sandbox_plan.is_some() {
        // One bound over every pull and vet, like the deploy's own.
        tokio::time::timeout(PREPARE_IMAGES_TIMEOUT, async {
            if let Some(plan) = app_plan.as_mut() {
                for (index, request) in plan.dockerfiles.clone() {
                    let dockerfile = crate::host::container_image::prepare(
                        &src_dir,
                        index,
                        &request,
                        &container_platform,
                    )
                    .await
                    .map_err(|e| e.context(format!("containers[{}] image", index)))?;
                    plan.set_dockerfile(index, &dockerfile);
                }
            }
            if let Some(plan) = sandbox_plan.as_mut() {
                for (index, request) in plan.dockerfiles.clone() {
                    let dockerfile = crate::host::container_image::prepare(
                        &src_dir,
                        index,
                        &request,
                        &container_platform,
                    )
                    .await
                    .map_err(|e| e.context("prepare the managed sandbox image"))?;
                    plan.set_dockerfile_absolute(index, &dockerfile);
                    sandbox_pinned = Some((request, dockerfile));
                }
            }
            anyhow::Ok(())
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "preparing container images took longer than {} s",
                PREPARE_IMAGES_TIMEOUT.as_secs()
            )
        })??;
    }
    if let Some(plan) = &app_plan {
        plan.write()?;
    }
    let declares_containers = app_plan.is_some();

    let scope_key = match target.environment() {
        Some(env) => crate::host::credentials::Scope::environment(env).key(),
        None => crate::host::credentials::Scope::app(app).key(),
    };
    let env_owned = s3::cello_cli_env(cfg, &scope_key);
    let mut env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    env.push(("CELLO_CONTAINER_PLATFORM", container_platform.as_str()));
    // The ordered fleet deploy (SPEC, Void platform proxy): every script
    // staged with `cello deploy --no-activate` — the cohosted scripts first
    // (each skipped when unchanged), the tenant app last — the Void
    // migrations of a redeploy running against that staged generation
    // through `cello invoke`, then one `cello activate` serving the
    // generation. A Void app with a merged root renders its proxy here —
    // with the token the merge above ensured, read once for the whole
    // deploy — plus its sandbox controller when one staged (the
    // controller's lower order stages it first), while any other app
    // stages exactly one script, as before. The shared invocation fails
    // the deploy on a non-UTF-8 deploy root (work-dir-derived paths are
    // operator-influenced) instead of panicking the deploy task.
    let cohosted = if let Some(proxy_token) = &void_proxy_token {
        let mut scripts = Vec::new();
        if let Some(staged) = &staged_sandbox {
            let planned = sandbox_plan
                .as_ref()
                .context("staged sandbox controller declares no containers")?;
            // Blocking tree I/O (the build context walk): off the async
            // workers, as the other blocking reads in this pipeline.
            let image_digest = match sandbox_pinned.clone() {
                None => None,
                Some((request, pinned)) => {
                    let src = src_dir.clone();
                    let context = tokio::task::spawn_blocking(move || {
                        crate::host::container_image::context_digest(&src, &request)
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("build context digest failed: {}", e))??;
                    Some(void_sandbox::dockerfile_image_digest(&pinned, &context)?)
                }
            };
            let mut rendered = staged.render(planned.value(), image_digest)?;
            // The controller deploys from a staging dir while its pinned
            // Dockerfile sits in the vetted build context: Cello builds it
            // only with that context named as a read root.
            rendered.read_root = sandbox_pinned
                .as_ref()
                .and_then(|(_, pinned)| pinned.parent())
                .map(Path::to_path_buf);
            scripts.push(rendered);
        }
        scripts.push(void_proxy::render_proxy(&void_proxy::ProxyRenderCtx {
            app_id: &app.id,
            app_slug: &app.slug,
            proxy_token,
            api_origin: &cfg.public_api_origin(),
            environment_id: target.environment().map(|env| env.id.as_str()),
            operator: &cfg.void_proxy,
            settings: &proxy_settings,
        }));
        scripts
    } else {
        Vec::new()
    };
    let cello = void_cohost::CelloDeploy {
        cello_bin: cfg.cello_bin.as_str(),
        env: &env,
        bucket: bucket.as_str(),
        endpoint: cfg.s3_endpoint.as_str(),
        region: cfg.aws_region.as_str(),
        timeout: Duration::from_secs(120),
        sourcemap: None,
    };
    // The Worker map Cello writes for the Errors tab: in the work dir beside
    // the checkout, never inside the deploy root. Cello warns and writes
    // nothing for asset-only and Python projects, and for a `no_bundle`
    // entry without a sibling map it accepts; a missing file below then
    // means no worker map.
    let worker_map_path = work.join("worker.js.map");
    // A tenant build script runs with the whole work dir writable, so it may
    // have planted this path — a decoy file Cello would leave in place for
    // unmapped projects, or a symlink Cello's runner-owned write would
    // follow. The tree is runner-owned again by now and no tenant process
    // runs past this point, so drop whatever sits there: whatever Cello
    // writes afterwards is its own. If anything survives, refuse to deploy:
    // Cello's write would follow a surviving symlink.
    let _ = tokio::fs::remove_file(&worker_map_path).await;
    let _ = tokio::fs::remove_dir_all(&worker_map_path).await;
    match tokio::fs::symlink_metadata(&worker_map_path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => anyhow::bail!("could not clear the worker source map path before deploy"),
        Err(e) => return Err(e).context("check the worker source map path before deploy"),
    }
    let app_side = void_cohost::FleetApp {
        dir: &deploy_root,
        cwd: Some(&work),
        timeout: if declares_containers {
            void_cohost::CONTAINER_DEPLOY_TIMEOUT
        } else {
            Duration::from_secs(120)
        },
        sourcemap: Some(&worker_map_path),
        read_root: Some(&src_dir),
    };
    let mut migrated_staged = false;
    let mut migrated_tenant_staged = false;
    // A diverted flip (static live, or a live worker missing a database the
    // new generation migrates) holds its route from the canary to the
    // reload: hoisted here because the reload (and its failure path) runs
    // after both branches below join.
    let mut diverted = false;
    // True once this deploy recorded its own divert hold row: only its own
    // early-failure paths release the hold. A divert inheriting a row leaves
    // the row and the memory hold alone — only a successful publish releases
    // an inherited hold.
    let mut divert_hold_created = false;
    let mut route_hold: Option<crate::host::edge_table::RouteHold> = None;
    let mut old_pins: Option<(Vec<(String, String)>, String)> = None;
    // Void apps split the ordered deploy around their migrations: every
    // script staged first, the migrations driven against that staged
    // generation, then the one activate serving it. Every other app stages
    // and activates as one step, as before.
    let (stats, environment) = if void_app {
        let staged = void_cohost::stage_fleet_in_order(
            pool,
            &app.id,
            target.environment_id(),
            &cello,
            &cohosted,
            &app_side,
        )
        .await?;
        // The row the deploy targets must still be there before the fleet
        // starts: for a preview, the environment's row (a delete raced
        // this build). The staged migrate below can (re)start the fleet,
        // so the check runs before it.
        let environment = load_deploy_target(pool, procs, app, target).await?;
        // Staged migrations run against the previous generation — but only
        // when one was ever deployed. A first deploy has no servable
        // generation (a fleet cannot serve before the first activate writes
        // its pointer, so a health gate here could never pass): it skips
        // straight to the canary and activate below, and the post-activation
        // delivery runs its migrations against the adopted fleet. A parked
        // (scale-to-zero) fleet still wakes here on redeploys, so the
        // candidate is available to run migrations without public traffic
        // on it — the edge still routes the old generation until the
        // activate below. A previously deployed fleet that cannot boot has
        // no node for the staged invoke: with pending migration files the
        // deploy fails here rather than serving the new code on the old
        // schema, and with an empty tree the post-activation delivery below
        // runs, as before.
        let previously_deployed = match target.environment() {
            Some(env) => env.is_deployed(),
            None => app.is_deployed(),
        };
        if previously_deployed {
            match ensure_prior_fleet_healthy(pool, cfg, procs, logs, app, environment.as_ref())
                .await
            {
                Ok(()) => {
                    let deploy_id = progress.id.clone().unwrap_or_else(|| commit_sha.clone());
                    snapshot_production_d1_before_migrate(
                        &cello,
                        SnapshotInputs {
                            cfg,
                            scope_key: &scope_key,
                            app,
                            target,
                            deploy_id: &deploy_id,
                            deploy_root: &deploy_root,
                            src_dir: &src_dir,
                            progress: &mut *progress,
                        },
                    )
                    .await?;
                    // Staged migrations invoke the new worker on the live
                    // node through `cello invoke` — but only when the serving
                    // worker binds every database about to be migrated (a
                    // staged invoke against a database the live version never
                    // bound fails the deploy at `migrate` with `D1_ERROR:
                    // route RPC __D1Database …` — proven live, the D1 route
                    // has no store behind it until the new worker runs, and
                    // only activation provisions the database). A worker
                    // live version binding every migrating database migrates
                    // here, before activation, so the previous generation
                    // keeps serving on any failure. A static/asset-only live
                    // version — or a live worker that never bound a migrating
                    // database — diverts below: hold its route (503
                    // Starting), activate, reload onto the new generation,
                    // then migrate against that reloaded fleet before the
                    // route publish below. New code never serves on an old
                    // schema: the old version is replaced by 503s for the
                    // window, never by the new worker unmigrated. Anything
                    // else (missing or unparsable live config) refuses
                    // rather than activating blind.
                    let live_json: Option<&str> = match target.environment() {
                        Some(env) => env.deployed_config.as_deref(),
                        None => app.deployed_config.as_deref(),
                    };
                    let migrating = migrating_d1_databases(&deploy_root).await?;

                    match decide_staged_delivery(live_json, &migrating) {
                        StagedDelivery::Staged => {
                            // A stop past here would leave D1 half-migrated:
                            // claim `Migrating` (and the point of no return)
                            // before the staged delivery runs.
                            claim_migrating_stage(pool, fence, &mut *progress).await?;
                            migrate_void_app_staged(
                                MigrateInputs {
                                    pool,
                                    cfg,
                                    app,
                                    target,
                                    src_dir: &src_dir,
                                    deploy_root: &deploy_root,
                                    commit_sha: &commit_sha,
                                    progress: &mut *progress,
                                },
                                &cello,
                                &staged,
                            )
                            .await?;
                            migrated_staged = true;
                            // Preview auto-seed: the synthetic seed lands
                            // right after the staged migrations, before any
                            // traffic can reach the candidate. Production
                            // never seeds; a missing seed file is a quiet
                            // skip.
                            seed_preview_after_migrate(
                                cfg,
                                &cello,
                                &scope_key,
                                &deploy_root,
                                &src_dir,
                                target,
                                &mut *progress,
                            )
                            .await?;
                        }
                        StagedDelivery::DivertStatic => {
                            progress
                                .log(
                                    DeployStatus::Deploying,
                                    "migrate: the live version is static/asset-only (no worker); holding its route (503 Starting) while the new worker activates, reloads and migrates before serving traffic\n",
                                )
                                .await?;
                            diverted = true;
                        }
                        StagedDelivery::DivertUnbound(missing) => {
                            progress
                                .log(
                                    DeployStatus::Deploying,
                                    &format!(
                                        "migrate: the live worker never bound {}; holding its route (503 Starting) while the new database is migrated — the app is briefly unavailable during activate→reload→migrate→publish, then serves the migrated generation\n",
                                        quoted(&missing.iter().map(String::as_str).collect::<Vec<_>>())
                                    ),
                                )
                                .await?;
                            diverted = true;
                        }
                        StagedDelivery::Refuse(reason) => {
                            anyhow::bail!(
                                "migrate: {reason} (the previous generation keeps serving; redeploy to retry)"
                            );
                        }
                    }
                }
                Err(error) => {
                    refuse_staged_unavailable(
                        &mut *progress,
                        has_pending_void_migrations(&src_dir).await?,
                        &error,
                    )
                    .await?;
                }
            }
        }
        // Pre-activation canary: the staged generation proves it serves
        // before the one activate moves the pointer — a redeploy after its
        // staged migrate above, a first deploy, and the staged-unreachable
        // fallback alike. A failed probe fails the deploy here with nothing
        // activated, so the previous generation keeps serving.
        probe_staged_generation(
            cfg,
            &cello,
            &staged,
            void_proxy_token.as_deref(),
            &mut *progress,
        )
        .await?;
        // A diverted flip holds its route from here: the hold
        // starts after the canary above, so a bad build fails with the
        // route untouched — and the serving pins are captured before the
        // activate moves the pointer, so a post-activate failure can
        // reactivate them. Until the release after the migrate below, the
        // held target's hosts answer 503 Starting instead of reaching the
        // new worker before its migrations complete. A row the last divert
        // left behind is the last good pins (its restore failed closed):
        // inherit it instead of capturing the current pointer — which may
        // already be the failed generation — and never overwrite it here.

        if diverted {
            let hold_key = divert_hold_key(app, target);
            let inherited_pins = inherited_divert_pins(pool, &hold_key).await?;
            let held_target = held_target_for(app, target);
            route_hold = Some(crate::host::edge_table::RouteHold::hold(held_target));
            if let Err(e) = crate::host::edge_table::push_routes(pool, cfg).await {
                if inherited_pins.is_none() {
                    drop(route_hold.take());
                    anyhow::bail!(
                        "migrate: holding the route failed ({e:#}); nothing activated, the previous version keeps serving"
                    );
                }
                // Inherited: the row still names the last good pins, so keep
                // the hold (disarm the guard's drop) instead of opening the
                // route onto a possibly failed generation.
                if let Some(held) = route_hold.as_mut() {
                    held.keep();
                }
                anyhow::bail!(
                    "migrate: holding the route failed ({e:#}); nothing activated, the route stays held (503) on the last good pins"
                );
            }
            match inherited_pins {
                Some(pins) => {
                    old_pins = Some(pins);
                }
                None => match capture_serving_pins(&cello, &staged.primary).await {
                    Ok(pins) => {
                        // Persist the hold with the pins before the activate moves
                        // the pointer: a restart from here on must re-hold the
                        // route and reactivate these pins. A failed persist fails
                        // the deploy with nothing activated, like a failed
                        // capture.
                        match serde_json::to_string(&pins.0) {
                            Ok(pins_json) => {
                                let env_id = target.environment().map(|env| env.id.as_str());
                                if let Err(e) = crate::deployment_target::record_divert_hold(
                                    pool, &hold_key, &app.id, env_id, &pins_json, &pins.1,
                                )
                                .await
                                {
                                    release_divert_hold(
                                        pool,
                                        cfg,
                                        &mut route_hold,
                                        &mut *progress,
                                        app,
                                        target,
                                    )
                                    .await;
                                    anyhow::bail!(
                                        "migrate: persisting the route hold failed ({e:#}); nothing activated, the previous version keeps serving"
                                    );
                                }
                            }
                            Err(e) => {
                                release_divert_hold(
                                    pool,
                                    cfg,
                                    &mut route_hold,
                                    &mut *progress,
                                    app,
                                    target,
                                )
                                .await;
                                anyhow::bail!(
                                    "migrate: encoding the serving pins failed ({e:#}); nothing activated, the previous version keeps serving"
                                );
                            }
                        }
                        divert_hold_created = true;
                        old_pins = Some(pins);
                    }
                    Err(e) => {
                        release_divert_hold(
                            pool,
                            cfg,
                            &mut route_hold,
                            &mut *progress,
                            app,
                            target,
                        )
                        .await;
                        anyhow::bail!(
                            "migrate: capturing the serving pins failed ({e:#}); nothing activated, the previous version keeps serving"
                        );
                    }
                },
            }
        }
        let stats = match activate_after_staged_migrate(pool, app, target, &cello, staged, progress)
            .await
        {
            Ok(stats) => stats,
            Err(e) => {
                if activate_failure_restores_inherited_hold(
                    divert_hold_created,
                    &route_hold,
                    &old_pins,
                ) {
                    if let Some(held) = route_hold.as_mut() {
                        // The pointer may have moved, so restore the row's
                        // pins fail-closed instead of releasing the hold onto
                        // a possibly new, unmigrated generation.
                        return Err(abort_diverted_deploy(
                            DivertAbort {
                                pool,
                                cfg,
                                procs,
                                logs,
                                app,
                                target,
                                cello: &cello,
                                old_pins: &old_pins,
                                hold: held,
                                progress: &mut *progress,
                            },
                            e,
                        )
                        .await);
                    }
                }
                release_divert_hold(pool, cfg, &mut route_hold, &mut *progress, app, target).await;
                return Err(e);
            }
        };
        (stats, environment)
    } else {
        // Non-Void apps stage the same ordered generation and run the tenant
        // D1 migrations between stage and activate — but only when a previous
        // generation was ever deployed. A first deploy has no servable
        // generation (a fleet cannot serve before the first activate writes
        // its pointer, so a health gate here could never pass): it migrates
        // after activation below, against the adopted fleet. A failed
        // migration still fails the deploy with nothing activated on a
        // redeploy, so the previous generation keeps serving. A native app
        // that declares an `ai`/`send_email` binding still carries the
        // cohosted proxy (and its token); other non-Void apps do not.
        let staged = void_cohost::stage_fleet_in_order(
            pool,
            &app.id,
            target.environment_id(),
            &cello,
            &cohosted,
            &app_side,
        )
        .await?;
        let environment_before_activate = load_deploy_target(pool, procs, app, target).await?;
        let previously_deployed = match target.environment() {
            Some(env) => env.is_deployed(),
            None => app.is_deployed(),
        };
        if previously_deployed {
            match ensure_prior_fleet_healthy(
                pool,
                cfg,
                procs,
                logs,
                app,
                environment_before_activate.as_ref(),
            )
            .await
            {
                Ok(()) => {
                    let deploy_id = progress.id.clone().unwrap_or_else(|| commit_sha.clone());
                    snapshot_production_d1_before_migrate(
                        &cello,
                        SnapshotInputs {
                            cfg,
                            scope_key: &scope_key,
                            app,
                            target,
                            deploy_id: &deploy_id,
                            deploy_root: &deploy_root,
                            src_dir: &src_dir,
                            progress: &mut *progress,
                        },
                    )
                    .await?;
                    // Same point of no return as the Void staged delivery:
                    // a stop mid-apply would leave D1 half-migrated.
                    claim_migrating_stage(pool, fence, &mut *progress).await?;
                    migrate_tenant_d1(cfg, &cello, &scope_key, &deploy_root, &mut *progress)
                        .await?;
                    migrated_tenant_staged = true;
                    seed_preview_after_migrate(
                        cfg,
                        &cello,
                        &scope_key,
                        &deploy_root,
                        &src_dir,
                        target,
                        &mut *progress,
                    )
                    .await?;
                }
                Err(error) => {
                    refuse_staged_unavailable(
                        &mut *progress,
                        has_pending_tenant_migrations(&deploy_root).await?,
                        &error,
                    )
                    .await?;
                }
            }
        }
        probe_staged_generation(
            cfg,
            &cello,
            &staged,
            void_proxy_token.as_deref(),
            &mut *progress,
        )
        .await?;
        // A stop in the probe window must not activate: the staged pointer is
        // the last irreversible step before the fleet serves it. The commit
        // and the stop check are one atomic step, so a 200 answer for a stop
        // always means this activation does not happen.
        progress.commit_cancel()?;
        let stats =
            void_cohost::activate_staged(pool, &app.id, target.environment_id(), &cello, staged)
                .await?;
        let environment = load_deploy_target(pool, procs, app, target).await?;
        (stats, environment)
    };
    // The activation above ran past the point of no return, so a stop from
    // here answers 409 (the run committed) and cannot abort the rest of the
    // pipeline: the generation is already on the fleet. Every failure below
    // runs the diverted abort (reactivate the captured pins, reload, release
    // the hold, push): one error route, so no post-activate exit can drop
    // the hold while the new, unmigrated generation serves. A non-diverted
    // run holds nothing, so its error returns unchanged.
    let mut fleet_stopped_early = false;
    // Cello's map (when it wrote one) is final: read it now, chained through
    // the build's own entry map when one exists. The sourcemap store below
    // runs past the error block, so this lives outside it — and it is
    // infallible (a missing map becomes a log string), never abort-worthy.
    let worker_map = crate::host::sourcemaps::read_cello_worker_map(&deploy_root, &worker_map_path)
        .await
        .map_err(|e| format!("{e:#}"));
    // The exact config this attempt activates, captured from trusted deploy
    // data below and carried to the generation-checked activation. Never
    // re-read from the singleton app row as activation evidence.
    let mut activated_config_fingerprint: Option<String> = None;
    let post_activate: anyhow::Result<()> = async {
        for line in stats.log_lines() {
            progress.log(DeployStatus::Deploying, &line).await?;
        }

        // Only production records the deployed Wrangler config on the app row:
        // it is what the app's storage views render, and a preview's config
        // must not overwrite it. A preview records its own config on its
        // environment row (`environment.deployed_config`, F3) instead, so the
        // data routes resolve the preview's bindings from the preview's config,
        // never production's. The record lives on the row rather than in the
        // preview's bucket prefix because the prefix is tenant-writable (the
        // preview's own scoped key and release command can overwrite it) while
        // the runner reads it back to hand to `cello` as config. Unconditional —
        // except on a diverted flip, which records the new config only after its
        // post-reload migrate succeeds below: an abort reactivates the old pins,
        // so the row must keep describing the old (still serving) config, or the
        // next deploy would decide `Staged` and invoke against a live node that
        // never bound the database. A deploy that drops the config file clears
        // the row instead of resurrecting stale bindings.
        let new_config = effective_config(&deploy_root).await;
        activated_config_fingerprint =
            Some(crate::config_fingerprint::activated_config_fingerprint(new_config.as_deref()));
        if !diverted {
            if environment.is_none() {
                db::set_deployed_config(pool, &app.id, new_config.as_deref()).await?;
            } else if let Some(env) = target.environment() {
                db::set_environment_deployed_config(pool, &env.id, new_config.as_deref()).await?;
            }
        }

        progress.check_cancel()?;
        progress.step = "start";
        // A diverted flip reloads onto the new generation while the route stays
        // held; the migrate below runs against that reloaded fleet, and a
        // failure there restores the captured pins (the pointer moved at the
        // activate above), so the previous version keeps serving instead of
        // stranding the new code behind the hold. Any other deploy fails open
        // as before.
        async {
            match &environment {
                Some(_) => {
                    let Some(env) = target.environment() else {
                        anyhow::bail!("environment deploy without its environment row");
                    };
                    supervisor::ensure_environment_fleet(pool, cfg, procs, logs, env).await?;
                    // A failed adoption fails the deploy with Cello's error: without
                    // this the old generation keeps serving and the row still says
                    // Success.
                    supervisor::reload_environment_fleet(env)
                        .await
                        .fail_deploy_on_failed(&supervisor::env_fleet_key(
                            &env.app_slug,
                            &env.label,
                        ))?;
                    Ok(())
                }
                None => {
                    supervisor::ensure_fleet(pool, cfg, procs, logs, app).await?;
                    supervisor::reload_fleet(app)
                        .await
                        .fail_deploy_on_failed(&app.slug)?;
                    Ok(())
                }
            }
        }
        .await?;
        // A non-diverted deploy releases here (no hold exists for it): the
        // guarded publish below republishes the route. A diverted flip keeps
        // its hold through the migrate below and releases there, so the
        // publish only ever republishes a migrated generation. (The guard's
        // drop is the backstop for any later `?` — the next tick then rebuilds
        // the table with the route restored.)
        if !diverted {
            if let Some(mut held) = route_hold.take() {
                held.release();
            }
        }

        // "Running" (and this row's success) means the fleet answers its
        // health/ready gate — not just that Cello was spawned. The reload above
        // races a cold boot (`started Cello` then `reload failed (connection
        // error)` within milliseconds), so confirm the gate before calling the
        // deploy live. This deploy holds the app's claim, so the wait ends the
        // moment the fleet is no longer a live child: a crash fails the deploy at
        // once, and a stop or teardown in the window (nobody wants it serving,
        // and a delete is queued on the claim) completes it as before.
        let fleet_port = match &environment {
            Some(env) => env.listen_port,
            None => app.listen_port,
        };
        if let Some(port) = fleet_port {
            let budget = std::time::Duration::from_secs(cfg.wake_timeout_s.max(1));
            tokio::select! {
                healthy = crate::host::sleep::wait_healthy(cfg, port, budget) => {
                    if !healthy {
                        anyhow::bail!("fleet not healthy within {}s", cfg.wake_timeout_s);
                    }
                }
                fate = supervisor::fleet_gone(procs, &fleet) => match fate {
                    supervisor::FleetFate::Removed => {
                        tracing::info!(fleet = %fleet, "fleet stopped before its health gate; deploy recorded");
                        fleet_stopped_early = true;
                    }
                    supervisor::FleetFate::Exited(why) => {
                        anyhow::bail!("cello exited before answering its health gate: {why}");
                    }
                },
            }
        }
        // Candidate fleet healthy (or adopted): it stages next. A newer
        // generation that won meanwhile stops this run before any migration
        // touches durable state.
        if !super::target_fence::step(pool, fence, TargetDeployStatus::Staging).await? {
            anyhow::bail!("deploy superseded: a newer generation won the target; not migrating");
        }

        // Migrations resolve here (applied against the staged candidate above,
        // applied against the adopted fleet below, or verified current — a stop
        // in the window defers them with a redeploy note in the deploy log).
        if !super::target_fence::step(pool, fence, TargetDeployStatus::Migrating).await? {
            anyhow::bail!("deploy superseded: a newer generation won the target; not migrating");
        }

        // D1 migrations for Void apps (SPEC, Deploy pipeline): a staged-path
        // redeploy already ran them against the staged generation above, so only
        // a first deploy — a fleet no staged invoke could reach — or a diverted
        // flip runs them here, against the adopted fleet, before the deploy is
        // marked success. A diverted flip holds its route (503) across this, so
        // public traffic never reaches the new worker unmigrated; a failure
        // restores the captured pins. A stop in the window skips them like it
        // skips the gate (redeploy to run them); anything else failing fails
        // the deploy.
        if void_app && !migrated_staged && !fleet_stopped_early {
            if diverted {
                // The first touch creates databases the live version never
                // bound: a staged invoke cannot migrate them (the D1 route has
                // no store behind it until the worker runs — proven live, the
                // post-activate staged-pins invoke fails the same D1_ERROR as
                // the pre-activation one), so the diverted delivery runs
                // against the reloaded fleet, like a first deploy. The claim
                // is the point of no return: a stop past it is refused, like
                // the staged path. A newer generation cannot exist here
                // (same-app deploys serialize on the app claim), so a failure
                // restores the captured pins below.
                let diverted_migrate: anyhow::Result<()> = async {
                    claim_migrating_stage(pool, fence, &mut *progress).await?;
                    migrate_void_app(MigrateInputs {
                        pool,
                        cfg,
                        app,
                        target,
                        src_dir: &src_dir,
                        deploy_root: &deploy_root,
                        commit_sha: &commit_sha,
                        progress: &mut *progress,
                    })
                    .await?;
                    seed_preview_after_migrate(
                        cfg,
                        &cello,
                        &scope_key,
                        &deploy_root,
                        &src_dir,
                        target,
                        &mut *progress,
                    )
                    .await?;
                    Ok(())
                }
                .await;
                diverted_migrate?;
                // The reloaded fleet runs the migrated generation: the new
                // config describes what serves now, and the persisted hold
                // must go in the same transaction — a crash between the two
                // would leave boot reactivating the old pins while the row
                // already names the new config. Then release the memory hold
                // so the guarded publish below republishes the route.
                crate::deployment_target::record_deployed_config_and_clear_hold(
                    pool,
                    &app.id,
                    target.environment().map(|env| env.id.as_str()),
                    new_config.as_deref(),
                    &divert_hold_key(app, target),
                )
                .await?;
                if let Some(mut held) = route_hold.take() {
                    held.release();
                }
            } else {
                migrate_void_app(MigrateInputs {
                    pool,
                    cfg,
                    app,
                    target,
                    src_dir: &src_dir,
                    deploy_root: &deploy_root,
                    commit_sha: &commit_sha,
                    progress: &mut *progress,
                })
                .await?;
                seed_preview_after_migrate(
                    cfg,
                    &cello,
                    &scope_key,
                    &deploy_root,
                    &src_dir,
                    target,
                    &mut *progress,
                )
                .await?;
            }
        } else if void_app && !migrated_staged {
            if diverted {
                // The fleet vanished mid-deploy (a teardown raced it): nothing
                // can run the migrations, so unhold and let the publish below
                // point the route at the new generation like any other deploy
                // whose fleet stopped early — a redeploy recovers. The deploy
                // still publishes, so the new config is recorded as before.
                crate::deployment_target::record_deployed_config_and_clear_hold(
                    pool,
                    &app.id,
                    target.environment().map(|env| env.id.as_str()),
                    new_config.as_deref(),
                    &divert_hold_key(app, target),
                )
                .await?;
                if let Some(mut held) = route_hold.take() {
                    held.release();
                }
            }
            progress
            .log(
                DeployStatus::Deploying,
                "migrate: skipped (the fleet stopped before its health gate; redeploy to run migrations)\n",
            )
            .await?;
        }
        Ok(())
    }
    .await;
    // One error route for everything past the activate: a diverted flip
    // still holds its route here, so restore the captured pins (the abort
    // reactivates, reloads, releases and pushes); anything else returns the
    // failure unchanged.
    if let Err(e) = post_activate {
        if let Some(held) = route_hold.as_mut() {
            return Err(abort_diverted_deploy(
                DivertAbort {
                    pool,
                    cfg,
                    procs,
                    logs,
                    app,
                    target,
                    cello: &cello,
                    old_pins: &old_pins,
                    hold: held,
                    progress: &mut *progress,
                },
                e,
            )
            .await);
        }
        return Err(e);
    }
    // D1 migrations for non-Void apps: a redeploy already ran them between
    // stage and activate above, so only a first deploy — or a redeploy whose
    // prior fleet could not boot — runs them here, against the adopted fleet,
    // before the deploy is marked success. A stop in the window skips them
    // like it skips the gate (redeploy to run them); anything else failing
    // fails the deploy. A rollback to an older sha never un-applies: Cello
    // skips already-applied rows and only applies what is pending.
    if !void_app && !migrated_tenant_staged && !fleet_stopped_early {
        migrate_tenant_d1(cfg, &cello, &scope_key, &deploy_root, &mut *progress).await?;
        seed_preview_after_migrate(
            cfg,
            &cello,
            &scope_key,
            &deploy_root,
            &src_dir,
            target,
            &mut *progress,
        )
        .await?;
    } else if !void_app && !migrated_tenant_staged {
        progress
            .log(
                DeployStatus::Deploying,
                "migrate: skipped (the fleet stopped before its health gate; redeploy to run migrations)\n",
            )
            .await?;
    }

    // Healthy: route it at the edge before the row says so. Every Success
    // write below re-applies the same transition, but a client that waits
    // for the row (the CLI's push note, the UI, the e2e) must not reach the
    // edge before its table carries the new target and get "Starting".
    // A stop that landed while the fleet came up must not take traffic: the
    // row says failed and the previous generation keeps serving.
    progress.check_cancel()?;
    // Generation-fenced activation: only the winning generation flips the
    // serving pointer, in the same transaction that supersedes the previous
    // serving row. A stale run (or one whose row closed) never reaches the
    // edge push below — the previous generation keeps serving.
    if !super::target_fence::activate_for_route(
        pool,
        fence,
        activated_config_fingerprint.as_deref(),
    )
    .await?
    {
        anyhow::bail!("deploy superseded: a newer generation won the target; not routing");
    }
    // Generation enforced at push: re-read the committed serving state and
    // refuse to publish anything behind it. Guard, legacy mark, and push
    // are one critical section, so a back-to-back activation cannot land
    // its route underneath a newer one.
    publish_guarded_route(pool, cfg, app, target, &commit_sha, fence).await?;

    // Per-deploy source maps for the Errors tab (symbolication at read
    // time): the Worker map `cello deploy --sourcemap` wrote, plus every
    // client map the build emitted. Best-effort — the deploy already
    // succeeded — so a failure is a log line, never a failed deploy.
    match crate::host::sourcemaps::store_deploy_maps(
        pool,
        cfg,
        &crate::host::sourcemaps::StoreMaps {
            app_id: &app.id,
            environment_id: target.environment_id(),
            bucket_uri: &bucket,
            sha: &commit_sha,
            deploy_root: &deploy_root,
        },
        worker_map,
    )
    .await
    {
        Ok(summary) => {
            progress
                .log(DeployStatus::Success, &format!("sourcemaps: {summary}\n"))
                .await?;
        }
        Err(e) => {
            progress
                .log(
                    DeployStatus::Success,
                    &format!("sourcemaps skipped: {e:#}\n"),
                )
                .await?;
        }
    }

    progress
        .log(DeployStatus::Success, "deploy complete\n")
        .await?;
    tracing::info!(fleet = %fleet, sha = %&commit_sha[..12.min(commit_sha.len())], "deploy ok");
    // It is live: status, fleet and reload are all done above, so the
    // worktree wipe runs detached. Nothing that waits on this deploy — the app
    // lock, the next push, a delete — is held open by it.
    tokio::spawn(wipe_worktree(work));
    Ok(())
}

/// Everything the `migrate` step borrows, grouped so each delivery stays a
/// plain function (eight loose parameters would need a lint exception,
/// which the repo does not add).
struct MigrateInputs<'a, 'b, 'c> {
    pool: &'a SqlitePool,
    cfg: &'a Config,
    app: &'a App,
    target: &'a DeployTarget,
    src_dir: &'a Path,
    deploy_root: &'a Path,
    commit_sha: &'a str,
    progress: &'b mut Progress<'c>,
}

/// What both migrate deliveries share: the pushed tree's migration files
/// plus the fleet's proxy token the worker checks.
struct MigrateSetup {
    files: Vec<void_migrate::MigrationFile>,
    proxy_token: String,
}

/// Claim the `Migrating` stage the moment a staged delivery starts applying
/// D1 migrations — before any migration runs, not after activation. Two
/// guarantees ride on this one call: a stop past here is refused (a stop
/// mid-migrate would leave D1 half-migrated — the commit is the point of no
/// return), and the attempt row reads `Migrating` from then on, so the CLI
/// reports `migrating` instead of `uploading` while the staged delivery
/// runs. The `Staging` step comes first: the transition table has no direct
/// `Checking → Migrating` edge. A superseded target bails here: a newer
/// generation won while the snapshot ran, so nothing here may touch durable
/// state. Harmless past activation, where both steps already applied (a
/// self-step applies, an out-of-order step passes through).
async fn claim_migrating_stage(
    pool: &SqlitePool,
    fence: &super::target_fence::TargetFence,
    progress: &mut Progress<'_>,
) -> anyhow::Result<()> {
    progress.commit_cancel()?;
    if !super::target_fence::step(pool, fence, TargetDeployStatus::Staging).await? {
        anyhow::bail!("deploy superseded: a newer generation won the target; not migrating");
    }
    if !super::target_fence::step(pool, fence, TargetDeployStatus::Migrating).await? {
        anyhow::bail!("deploy superseded: a newer generation won the target; not migrating");
    }
    Ok(())
}

/// Open the `migrate` step: the step line, the pushed tree's migration
/// files, and the fleet's token. The tree walk is blocking I/O, off the
/// async workers like the other blocking reads in this pipeline; the token
/// comes from the runner-owned merge earlier in this deploy (reused here,
/// never re-minted).
async fn begin_migrate(
    inputs: &mut MigrateInputs<'_, '_, '_>,
    detail: &str,
) -> anyhow::Result<MigrateSetup> {
    inputs
        .progress
        .step("migrate", DeployStatus::Deploying, detail)
        .await?;
    let environment_id = inputs.target.environment().map(|env| env.id.as_str());
    let src_dir = inputs.src_dir.to_path_buf();
    let files = tokio::task::spawn_blocking(move || {
        void_migrate::collect_migrations(&void_migrate::resolve_migrations_dir(&src_dir)?)
    })
    .await
    .map_err(|e| anyhow::anyhow!("migration collection failed: {}", e))??;
    let (proxy_token, _) =
        void_deploy::ensure_proxy_token(inputs.pool, &inputs.app.id, environment_id).await?;
    Ok(MigrateSetup { files, proxy_token })
}
/// A D1-side migration lock a dead attempt still holds: the worker keeps one
/// row (`name = 'app'`) in `_void_migration_lock` per database plus its
/// `_void_migration_attempts` record, and refuses every new attempt with
/// `migration already in progress for attempt <migatt_…>` until the holder
/// is terminal. A restart mid-migrate orphans the holder `running` forever,
/// wedging every later deploy with pending migrations on that database
/// (migrating a different database never contends — its lock lives in its
/// own D1 — which is how one deploy can pass while the wedge persists).
/// Recovery releases the holder only when all of these hold: the id names a
/// runner-driven attempt, its deployment closed with no live token, the lock
/// row still names it, and the lock is older than
/// [`DEAD_MIGRATION_LOCK_STALE_SECS`]. Anything else fails the deploy as
/// before — a live run's lock is never touched.
const DEAD_MIGRATION_LOCK_STALE_SECS: i64 = 1800;

/// What the dead-lock recovery needs beyond the protocol client: the cello
/// invocation shape for direct D1 reads/writes plus the deploy's identity.
/// Built by both migrate callers; `None` keeps the old fail-as-before path
/// (e.g. tests driving the protocol without a fleet).
struct LockRecoverCtx<'a> {
    pool: &'a SqlitePool,
    cfg: &'a Config,
    cello_bin: &'a str,
    bucket: String,
    endpoint: &'a str,
    region: &'a str,
    scope_key: String,
    app_id: &'a str,
    deploy_root: &'a Path,
}

/// The holder id is ours to interpolate: `migatt_` plus alphanumerics —
/// never quote it into SQL without this.
fn migration_holder_id_valid(id: &str) -> bool {
    id.len() > "migatt_".len()
        && id.starts_with("migatt_")
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A lock older than the stale budget is no live run's: a live migrate caps
/// at the 300 s worker execution plus retries, so 30 minutes is far past
/// any run that could still be driving it. Unparsable timestamps fail
/// closed toward keeping the lock.
fn migration_lock_stale(acquired_at: &str, now_ms: i64) -> bool {
    let Ok(acquired) = chrono::DateTime::parse_from_rfc3339(acquired_at) else {
        return false;
    };
    now_ms.saturating_sub(acquired.timestamp_millis())
        > DEAD_MIGRATION_LOCK_STALE_SECS.saturating_mul(1000)
}

/// The full reclaim rule: a known runner-driven attempt, a closed deployment
/// with no live token, the lock row still naming it, and a stale lock.
fn dead_lock_reclaimable(
    known_attempt: bool,
    deployment_closed: bool,
    holder_matches_lock: bool,
    lock_stale: bool,
) -> bool {
    known_attempt && deployment_closed && holder_matches_lock && lock_stale
}

/// Whether the deployment that drove one worker attempt is gone: no live
/// token under its key, and its legacy row terminal (or, with no legacy
/// row — a tip deploy whose row write failed carries its sha — no attempt
/// row for that sha still in flight). A live run always holds its token
/// until it ends, so a token alone vetoes the release.
async fn migration_deployment_closed(
    pool: &SqlitePool,
    app_id: &str,
    deployment_key: &str,
) -> bool {
    if crate::host::cancel::CANCELS.contains(deployment_key) {
        return false;
    }
    match db::get_deploy(pool, app_id, deployment_key).await {
        Ok(Some(row)) => row.status.is_terminal(),
        Ok(None) => {
            let in_flight: Option<(String,)> = sqlx::query_as(
                "SELECT td.id FROM target_deployment td \
                 JOIN deployment_target t ON t.id = td.target_id \
                 WHERE t.app_id = ? AND td.sha = ? \
                 AND td.status IN ('queued','building','checking','staging','migrating','activating') \
                 LIMIT 1",
            )
            .bind(app_id)
            .bind(deployment_key)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
            in_flight.is_none()
        }
        Err(_) => false,
    }
}

/// One `cello d1 execute --json` against this target's own bucket: the same
/// invocation shape the tenant migrator uses, so the SQL lands in the
/// tenant's own D1 only. Status-checked; stdout returned for the caller to
/// interpret.
async fn cello_d1_execute_output(
    ctx: &LockRecoverCtx<'_>,
    db_name: &str,
    sql: &str,
) -> anyhow::Result<crate::host::exec::CmdOutput> {
    let Some(project) = ctx.deploy_root.to_str() else {
        anyhow::bail!("deploy root is not valid UTF-8");
    };
    let env_owned = crate::host::s3::cello_cli_env(ctx.cfg, &ctx.scope_key);
    let container_platform = format!("linux/{}", go_arch(std::env::consts::ARCH));
    let mut env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    env.push(("CELLO_CONTAINER_PLATFORM", container_platform.as_str()));
    let args = [
        "d1",
        "execute",
        db_name,
        "--command",
        sql,
        "--json",
        project,
        "--bucket",
        ctx.bucket.as_str(),
        "--endpoint",
        ctx.endpoint,
        "--region",
        ctx.region,
    ];
    let output = crate::host::exec::run_cmd_output(
        ctx.cello_bin,
        &args,
        None,
        &env,
        std::time::Duration::from_secs(30),
    )
    .await?;
    if !output.status.success() {
        anyhow::bail!(
            "cello d1 execute failed: {}",
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(300)
                .collect::<String>()
        );
    }
    Ok(output)
}
/// A `cello d1 execute` read: the status-checked output parsed as JSON.
/// Callers run the same statement shape the tenant migrator uses, so the
/// SQL lands in the tenant's own D1 only.
async fn cello_d1_execute_json(
    ctx: &LockRecoverCtx<'_>,
    db_name: &str,
    sql: &str,
) -> anyhow::Result<serde_json::Value> {
    let output = cello_d1_execute_output(ctx, db_name, sql).await?;
    let stdout = String::from_utf8(output.stdout)
        .map_err(|e| anyhow::anyhow!("cello d1 execute output is not UTF-8: {e}"))?;
    serde_json::from_str(&stdout)
        .map_err(|e| anyhow::anyhow!("cello d1 execute output does not parse: {e}"))
}
/// A `cello d1 execute` write (the recovery's `DELETE`/`UPDATE`): the CLI
/// prints nothing on statements, so only the exit status matters — the
/// strict `SELECT` after verifies the actual state. Shares the invocation
/// (and the tenant scoping) with the read above.
async fn cello_d1_execute_write(
    ctx: &LockRecoverCtx<'_>,
    db_name: &str,
    sql: &str,
) -> anyhow::Result<()> {
    cello_d1_execute_output(ctx, db_name, sql).await.map(|_| ())
}
/// The verify read after a recovery write: exit status still decides
/// failure, but empty stdout means the `SELECT` matched no rows (the lock
/// is gone — the release worked), not a broken channel. Anything
/// non-empty must parse, so a garbled answer still vetoes.
async fn cello_d1_execute_optional_json(
    ctx: &LockRecoverCtx<'_>,
    db_name: &str,
    sql: &str,
) -> anyhow::Result<Option<serde_json::Value>> {
    let output = cello_d1_execute_output(ctx, db_name, sql).await?;
    let stdout = String::from_utf8(output.stdout)
        .map_err(|e| anyhow::anyhow!("cello d1 execute output is not UTF-8: {e}"))?;
    if stdout.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(&stdout)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("cello d1 execute output does not parse: {e}"))
}

/// The first data row of a `d1 execute --json` value: a bare array, an
/// object carrying the rows under `results`, or the row itself as a bare
/// object — what the CLI returns for a single-row `SELECT` (observed live:
/// `{"acquired_at":"…","attempt_id":"migatt_…"}`). Anything else (a scalar,
/// null, an empty array) is no row.
fn d1_first_row(value: &serde_json::Value) -> Option<&serde_json::Map<String, serde_json::Value>> {
    match value {
        serde_json::Value::Array(rows) => rows.first()?.as_object(),
        serde_json::Value::Object(map) => match map.get("results") {
            Some(results) => results.as_array()?.first()?.as_object(),
            // No `results` envelope: the object is the row itself.
            None => Some(map),
        },
        _ => None,
    }
}
/// Release a dead attempt's D1-side lock on every database it still holds,
/// then retry the migrate once with a fresh attempt: returns the retry's
/// response when at least one database released, `None` when the holder is
/// not provably dead (the caller fails with the original lock error). Every
/// step is guarded — an unknown attempt id or one owned by another app, a
/// live-or-unknown deployment, a lock naming another attempt, a fresh or
/// unreadable lock timestamp, or a failed verification all veto the
/// release — and the SQL mirrors the worker's own statements exactly
/// (`releaseAttemptLock` + `attemptUpdate`, closed as `failed`).
async fn recover_dead_migration_lock(
    ctx: &LockRecoverCtx<'_>,
    client: &void_migrate::MigrationClient,
    progress: &mut Progress<'_>,
    holder: &str,
    deployment_id: &str,
) -> Option<void_migrate::MigrateResponse> {
    if !migration_holder_id_valid(holder) {
        tracing::info!(
            holder,
            "dead-lock recovery: holder id is not a runner-driven attempt; keeping the lock"
        );
        return None;
    }
    let mapping = match crate::deployment_target::find_void_migration_attempt(
        ctx.pool, holder, ctx.app_id,
    )
    .await
    {
        Ok(mapping) => mapping,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "dead-lock recovery: attempt lookup failed");
            return None;
        }
    };
    let Some(mapping) = mapping else {
        tracing::info!(
            holder,
            "dead-lock recovery: holder names no runner attempt for this app; keeping the lock"
        );
        return None;
    };
    if !migration_deployment_closed(ctx.pool, ctx.app_id, &mapping.deployment_id).await {
        tracing::info!(
            holder,
            "dead-lock recovery: owning deployment still live, keeping the lock"
        );
        return None;
    }
    let db_names = match migrating_d1_databases(ctx.deploy_root).await {
        Ok(names) => names,
        Err(e) => {
            tracing::warn!(
                error = %format!("{e:#}"),
                "dead-lock recovery: cannot list the deploy's D1 databases; keeping the lock"
            );
            return None;
        }
    };
    if db_names.is_empty() {
        tracing::info!(
            holder,
            "dead-lock recovery: the deploy declares no D1 databases; keeping the lock"
        );
        return None;
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    // A dead attempt can hold several databases (one lock row each): release
    // in every matching one first, then retry once — stopping at the first
    // would leave the rest wedged for the next deploy to clear.
    let mut released = 0;
    for db_name in &db_names {
        if recover_dead_lock_in_db(
            ctx,
            progress,
            holder,
            &mapping.deployment_id,
            db_name,
            now_ms,
            released == 0,
        )
        .await
        .is_some()
        {
            released += 1;
        }
    }
    if released == 0 {
        tracing::info!(
            holder,
            dbs = ?db_names,
            "dead-lock recovery: holder present in no D1 database; keeping the lock"
        );
        return None;
    }
    let attempt_id = void_migrate::mint_attempt_id();
    let _ = crate::deployment_target::record_void_migration_attempt(
        ctx.pool,
        &attempt_id,
        deployment_id,
    )
    .await;
    Some(client.migrate_app(&attempt_id, deployment_id).await)
}

/// Release the holder on one database when its lock row still names it and
/// the lock is stale: returns `Some` on success, `None` to try the next
/// database (or fail as before when none matched). Logs only when `log` is
/// set (the first release): one line per recovery, not per database.
async fn recover_dead_lock_in_db(
    ctx: &LockRecoverCtx<'_>,
    progress: &mut Progress<'_>,
    holder: &str,
    owner_deployment: &str,
    db_name: &str,
    now_ms: i64,
    log: bool,
) -> Option<()> {
    let lock_value = match cello_d1_execute_json(
        ctx,
        db_name,
        // Tenant-writable table: cap what the runner reads per column.
        "SELECT substr(attempt_id, 1, 64) AS attempt_id, substr(acquired_at, 1, 64) AS acquired_at \
         FROM _void_migration_lock WHERE name = 'app' LIMIT 1",
    )
    .await
    {
        Ok(value) => value,
        Err(e) => {
            tracing::warn!(
                db = %db_name,
                error = %format!("{e:#}").chars().take(300).collect::<String>(),
                "dead-lock recovery: lock read failed; keeping the lock"
            );
            return None;
        }
    };
    let Some(row) = d1_first_row(&lock_value) else {
        tracing::warn!(
            db = %db_name,
            raw = %serde_json::to_string(&lock_value).unwrap_or_default().chars().take(300).collect::<String>(),
            "dead-lock recovery: lock read answered an unrecognized shape; keeping the lock"
        );
        return None;
    };
    let holder_matches = row.get("attempt_id").and_then(|v| v.as_str()) == Some(holder);
    let stale = row
        .get("acquired_at")
        .and_then(|v| v.as_str())
        .is_some_and(|at| migration_lock_stale(at, now_ms));
    if !dead_lock_reclaimable(true, true, holder_matches, stale) {
        tracing::info!(
            db = %db_name,
            holder,
            lock_attempt = ?row.get("attempt_id").and_then(|v| v.as_str()),
            acquired_at = ?row.get("acquired_at").and_then(|v| v.as_str()),
            "dead-lock recovery: lock is live or names another attempt; keeping the lock"
        );
        return None;
    }
    if log {
        let _ = progress
            .log(
                DeployStatus::Deploying,
                &format!(
                    "migrate: releasing a dead migration lock (attempt {holder} owned by closed deploy {owner_deployment}); retrying with a fresh attempt\n"
                ),
            )
            .await;
    }
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let release_sql =
        format!("DELETE FROM _void_migration_lock WHERE name = 'app' AND attempt_id = '{holder}'");
    if let Err(e) = cello_d1_execute_write(ctx, db_name, &release_sql).await {
        tracing::warn!(
            db = %db_name,
            error = %format!("{e:#}").chars().take(300).collect::<String>(),
            "dead-lock recovery: lock delete failed"
        );
        return None;
    }
    let close_sql = format!(
        "UPDATE _void_migration_attempts SET status = 'failed', completed_at = '{now}', \
         error = 'released by the runner: owning deploy closed with the attempt still running' \
         WHERE attempt_id = '{holder}' AND status = 'running'"
    );
    if let Err(e) = cello_d1_execute_write(ctx, db_name, &close_sql).await {
        tracing::warn!(
            db = %db_name,
            error = %format!("{e:#}").chars().take(300).collect::<String>(),
            "dead-lock recovery: attempt close failed"
        );
        return None;
    }
    // Verify before retrying: the lock must be gone or name another attempt
    // (a concurrent run took it — never steal that one).
    let verify = match cello_d1_execute_optional_json(
        ctx,
        db_name,
        "SELECT substr(attempt_id, 1, 64) AS attempt_id FROM _void_migration_lock \
         WHERE name = 'app' LIMIT 1",
    )
    .await
    {
        Ok(value) => value,
        Err(e) => {
            tracing::warn!(
                db = %db_name,
                error = %format!("{e:#}").chars().take(300).collect::<String>(),
                "dead-lock recovery: lock verify read failed; keeping the lock"
            );
            return None;
        }
    };
    // No rows (empty stdout): the release worked, the lock is gone.
    let still_ours = verify
        .as_ref()
        .and_then(d1_first_row)
        .and_then(|row| row.get("attempt_id"))
        .and_then(|v| v.as_str())
        == Some(holder);
    if still_ours {
        tracing::warn!(db = %db_name, "dead-lock recovery: lock still held after release");
        return None;
    }
    Some(())
}

/// Fail-closed probe-miss classification: when the deploy has pending
/// migrations, an answered probe that is not the v2 migration endpoint
/// fails the deploy instead of falling through to "no migrations to run"
/// and activating new code over the old schema. Two pending shapes:
/// pushed `db/migrations` files, or D1 bindings on a prebuilt upload bundle
/// whose bundled migrations only the worker knows (an upload-sourced
/// project has no tree files to check). A 3xx means a redirect rule caught
/// the probe path; a 2xx without the v2 shape (including a page served by
/// a rewrite) means the worker is not answering its own migration
/// endpoint. Anything else (a legacy-only runtime's 404, a 5xx) keeps the
/// tree-driven decision below — except the prebuilt-upload+D1 shape, which
/// has no tree to fall back on: any answered miss leaves its bundled
/// migrations unverifiable, so it refuses instead of going green.
/// Git-built trees are never in that shape: their empty tree falls through
/// to the legacy path below like on main.
fn refuse_probe_miss(
    miss: &void_migrate::ProbeError,
    files_empty: bool,
    config_has_d1: bool,
    upload_sourced: bool,
) -> Option<String> {
    match miss {
        void_migrate::ProbeError::Http { status, preview }
            if (300..400).contains(status) && (!files_empty || config_has_d1) =>
        {
            Some(format!(
                "migration capabilities probe was redirected (HTTP {status}): a redirect rule is catching the worker's /__void/migrate/* endpoints, so the deploy cannot verify migrations ran and fails instead of serving new code over the old schema ({})",
                void_migrate::one_line(preview)
            ))
        }
        void_migrate::ProbeError::Shape { preview } if !files_empty || config_has_d1 => {
            Some(format!(
                "migration capabilities probe answered without the v2 migration shape while this deploy has pending migrations: a rewrite rule may be serving a page at /__void/migrate/*, or the worker is not serving its own code ({})",
                void_migrate::one_line(preview)
            ))
        }
        // Prebuilt upload bundle with D1 and no tree: a legacy runtime's 404
        // (or any other answered miss) still leaves the bundled migrations
        // unverifiable, so refuse instead of logging "no migrations to run".
        // Git-built trees keep main's behaviour here: an empty tree with D1
        // falls through to the legacy path, which logs the quiet skip.
        void_migrate::ProbeError::Http { status, preview }
            if files_empty && config_has_d1 && upload_sourced =>
        {
            Some(format!(
                "migration capabilities probe answered HTTP {status} while this upload pushes no db/migrations tree but declares D1 bindings: the worker bundle's migrations cannot be verified, so the deploy fails instead of serving new code over an unmigrated schema ({})",
                void_migrate::one_line(preview)
            ))
        }
        void_migrate::ProbeError::Shape { .. } => None,
        void_migrate::ProbeError::Http { .. }
        | void_migrate::ProbeError::TooLarge { .. }
        | void_migrate::ProbeError::Transport { .. } => None,
    }
}

async fn drive_migration_protocol(
    progress: &mut Progress<'_>,
    fleet: &str,
    files: &[void_migrate::MigrationFile],
    client: &void_migrate::MigrationClient,
    deploy_root: &Path,
    deployment_id: &str,
    recover: Option<&LockRecoverCtx<'_>>,
) -> anyhow::Result<()> {
    // An answered probe without a v2 shape means no v2 handler (a 404
    // from the inputs.app router, a legacy-only runtime), decided below
    // from the tree — unless the answer is a redirect or a page while the
    // deploy has pending migrations, which fails closed (see
    // `refuse_probe_miss`). A transport failure retries the probe twice
    // before the deploy fails.
    let mut capabilities = None;
    let mut answered_without_v2: Option<void_migrate::ProbeError> = None;
    let mut unreachable = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        match client.capabilities().await {
            Ok(caps) => {
                capabilities = Some(caps);
                break;
            }
            Err(void_migrate::ProbeError::Transport { message }) => {
                tracing::warn!(
                    fleet = %fleet,
                    attempt,
                    error = %message,
                    "migration capabilities probe failed"
                );
                unreachable = message;
            }
            Err(void_migrate::ProbeError::TooLarge { message }) => {
                anyhow::bail!("migration capabilities response too large: {}", message);
            }
            Err(other) => {
                answered_without_v2 = Some(other);
                break;
            }
        }
    }
    if let Some(caps) = capabilities {
        // Capability negotiation, as the platform's: the worker's dialect,
        // classifier and list hash must match the pushed tree's. Without
        // tree files (a CLI deploy of a prebuilt bundle) there is nothing
        // to check against, so the worker's self-verified bundle runs
        // unchecked — and says so in the log.
        let mut diffs = Vec::new();
        if caps.dialect != "sqlite" {
            diffs.push(format!(
                "dialect worker={} manifest=sqlite",
                void_migrate::one_line(&caps.dialect)
            ));
        }
        if caps.classifier_version != void_migrate::CLASSIFIER_VERSION {
            diffs.push(format!(
                "classifierVersion worker={} manifest={}",
                caps.classifier_version,
                void_migrate::CLASSIFIER_VERSION
            ));
        }
        if !files.is_empty() {
            let bundle =
                void_migrate::build_plan_bundle(files).map_err(|e| anyhow::anyhow!("{}", e))?;
            if caps.migration_list_hash != bundle.migration_list_hash {
                diffs.push(format!(
                    "migrationListHash worker={} manifest={}",
                    void_migrate::one_line(&caps.migration_list_hash),
                    bundle.migration_list_hash
                ));
            }
        }
        if !diffs.is_empty() {
            anyhow::bail!(
                "migration protocol v2 capability negotiation failed: deployed worker build differs from the pushed tree ({})",
                diffs.join("; ")
            );
        }
        if files.is_empty() {
            progress
                .log(
                    DeployStatus::Deploying,
                    "migrate: the pushed tree has no db/migrations; applying the worker's bundled migrations without a list-hash check\n",
                )
                .await?;
        }
        let attempt_id = void_migrate::mint_attempt_id();
        // Record the attempt beside our deployment id: a later deploy proves
        // a `migration already in progress` holder dead from this mapping
        // before releasing its D1-side lock. Best-effort: the table is
        // advisory, never on the deploy's critical path.
        let _ = crate::deployment_target::record_void_migration_attempt(
            progress.pool,
            &attempt_id,
            deployment_id,
        )
        .await;
        let mut response = client.migrate_app(&attempt_id, deployment_id).await;
        // A lock held by a dead attempt (a restart mid-migrate orphaned its
        // worker-side row `running`): release it when it provably owns no
        // live run, then retry once with a fresh attempt.
        if !response.ok {
            if let (Some(ctx), Some(holder)) = (
                recover,
                void_migrate::locked_holder_attempt(response.error.as_deref()),
            ) {
                if let Some(retry) =
                    recover_dead_migration_lock(ctx, client, progress, holder, deployment_id).await
                {
                    response = retry;
                }
            }
        }
        log_migrate_warnings(progress, &response).await?;
        if !response.ok {
            anyhow::bail!(
                "migration failed: {}",
                void_migrate::format_migration_failure(&response)
            );
        }
        log_migrate_outcome(progress, &response).await?;
        if caps.auth_endpoint.is_some() {
            client
                .migrate_auth()
                .await
                .map_err(|e| anyhow::anyhow!("{}", e))?;
            progress
                .log(
                    DeployStatus::Deploying,
                    "migrate: auth migrations applied\n",
                )
                .await?;
        }
        return Ok(());
    }
    let Some(miss) = answered_without_v2 else {
        anyhow::bail!(
            "could not reach the new worker's migration endpoint: {}",
            unreachable
        );
    };
    // No v2 handler: an older sqlite runtime — or a Postgres/MySQL app,
    // whose handlers serve the legacy endpoint only and need Hyperdrive.
    // The refusal runs before the empty-tree early return, so a prebuilt pg
    // tree (no `db/migrations`) can never deploy green with an empty DB.
    let config = effective_config(deploy_root)
        .await
        .and_then(|text| serde_json::from_str(&text).ok())
        .ok_or_else(|| {
            anyhow::anyhow!("cannot run migrations: the deployed config could not be read back")
        })?;
    // Fail closed when the probe answered but not with the migration
    // endpoint while the deploy has pending work: pushed `db/migrations`
    // files (refuse on redirect/page answers; a legacy 404 keeps the
    // tree-driven legacy path), or D1 bindings on a prebuilt upload bundle
    // with no tree (any answered miss refuses — the bundled migrations
    // cannot be verified any other way). Git-built trees with D1 but no
    // `db/migrations` keep main's behaviour: the legacy path below logs
    // the quiet skip.
    let upload_sourced =
        crate::api::void_platform::drive::is_void_project(progress.pool, progress.app_id)
            .await
            .unwrap_or(false);
    if let Some(reason) = refuse_probe_miss(
        &miss,
        files.is_empty(),
        void_migrate::config_has_d1(&config),
        upload_sourced,
    ) {
        anyhow::bail!("{reason}");
    }
    if void_migrate::config_has_hyperdrive(&config) && !void_migrate::config_has_d1(&config) {
        anyhow::bail!(
            "this Void app's migrations target Postgres/MySQL (the config has a `hyperdrive` binding and no D1), which Noite does not run; refusing to deploy with an empty database (move the app to D1: `database.dialect: \"sqlite\"` in void.json)"
        );
    }
    if files.is_empty() {
        progress
            .log(DeployStatus::Deploying, "migrate: no migrations to run\n")
            .await?;
        return Ok(());
    }
    let response = client
        .migrate_legacy()
        .await
        .map_err(|e| anyhow::anyhow!("{}", e))?;
    if !response.ok {
        anyhow::bail!(
            "migration failed: {}",
            void_migrate::format_migration_failure(&response)
        );
    }
    log_migrate_outcome(progress, &response).await?;
    Ok(())
}

/// Whether app migrations already completed for this deploy tree: a retry
/// after a runner restart re-advances the same SHA, and skipping the
/// migration endpoints guarantees the app's migrations are never run twice
/// for one deploy. Logs the skip under the `migrate` step.
async fn migrations_already_applied(
    app_id: &str,
    environment_id: Option<&str>,
    sha: &str,
    progress: &mut Progress<'_>,
) -> anyhow::Result<bool> {
    if !crate::deployment_target::migration_done(progress.pool, app_id, environment_id, sha).await?
    {
        return Ok(false);
    }
    progress
        .step(
            "migrate",
            DeployStatus::Deploying,
            "D1 migrations already applied for this deployment tree; skipping",
        )
        .await?;
    Ok(true)
}

/// Run a Void app's D1 migrations through the staged generation's in-worker
/// endpoints, before the activate serves them: the same protocol as
/// [`migrate_void_app`], delivered by `cello invoke` (operator token and
/// fleet HMAC over `CELLO_*`, like `cello d1 execute`) with the cohosted
/// pins plus the app as `--target`. Runs against this target's own fleet,
/// so a preview migrates its own D1 and never production's. A failure
/// fails the deploy with nothing activated, so the old version keeps
/// serving; applied migrations stay applied (forward-only).
async fn migrate_void_app_staged(
    inputs: MigrateInputs<'_, '_, '_>,
    cello: &void_cohost::CelloDeploy<'_>,
    staged: &void_cohost::StagedFleet,
) -> anyhow::Result<()> {
    let mut inputs = inputs;
    let app_id = inputs.app.id.clone();
    let environment_id = inputs.target.environment_id().map(str::to_string);
    let sha = inputs.commit_sha.to_string();
    if migrations_already_applied(&app_id, environment_id.as_deref(), &sha, inputs.progress).await?
    {
        return Ok(());
    }
    let setup = begin_migrate(&mut inputs, "D1 migrations via the staged worker").await?;
    let client = void_migrate::MigrationClient::staged(
        staged_invoke_target(cello, staged),
        setup.proxy_token,
    );
    let fleet = fleet_label(inputs.app, inputs.target);
    let deployment_id = inputs
        .progress
        .id
        .clone()
        .unwrap_or_else(|| inputs.commit_sha.to_string());
    let scope_key = match inputs.target.environment() {
        Some(env) => crate::host::credentials::Scope::environment(env).key(),
        None => crate::host::credentials::Scope::app(inputs.app).key(),
    };
    let recover = LockRecoverCtx {
        pool: inputs.pool,
        cfg: inputs.cfg,
        cello_bin: cello.cello_bin,
        bucket: cello.bucket.to_string(),
        endpoint: cello.endpoint,
        region: cello.region,
        scope_key,
        app_id: &inputs.app.id,
        deploy_root: inputs.deploy_root,
    };
    drive_migration_protocol(
        inputs.progress,
        &fleet,
        &setup.files,
        &client,
        inputs.deploy_root,
        &deployment_id,
        Some(&recover),
    )
    .await?;
    crate::deployment_target::record_migration_done(
        inputs.pool,
        &app_id,
        environment_id.as_deref(),
        &sha,
        &deployment_id,
    )
    .await?;
    Ok(())
}

/// The staged-generation invoke target the staged migrations and the
/// pre-activation canary share: the `cello` invocation's bucket, endpoint,
/// region and env (operator token and bucket credentials ride `CELLO_*`,
/// like `cello d1 execute`), the staged pins, and the app as `--target`.
/// One constructor, so the probe's `--target`/pins/bucket shape cannot
/// drift from the migrate's.
fn staged_invoke_target(
    cello: &void_cohost::CelloDeploy<'_>,
    staged: &void_cohost::StagedFleet,
) -> void_migrate::StagedTarget {
    let env: Vec<(String, String)> = cello
        .env
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    void_migrate::StagedTarget {
        cello_bin: cello.cello_bin.to_string(),
        env,
        bucket: cello.bucket.to_string(),
        endpoint: cello.endpoint.to_string(),
        region: cello.region.to_string(),
        pins: staged.generation.clone(),
        target: staged.primary.clone(),
    }
}

/// Pre-activation canary (SPEC, Deploy pipeline): `HEAD <probe path>`
/// against the staged generation through `cello invoke` — the staged pins
/// plus the app as `--target`, like the staged migrations — before the one
/// activate serves it. An answered status below 500 passes; a 5xx or a
/// missing answer (transport failure, over-cap body) fails the deploy here,
/// so the pointer never moves and the previous generation keeps serving. A
/// non-Void app has no proxy token, so none rides along — only the empty
/// string the staged invoke always carries. An empty
/// `RUNNER_DEPLOY_PROBE_PATH` disables the probe (a Cello without `invoke`)
/// and the deploy activates unprobed, as before.
async fn probe_staged_generation(
    cfg: &Config,
    cello: &void_cohost::CelloDeploy<'_>,
    staged: &void_cohost::StagedFleet,
    proxy_token: Option<&str>,
    progress: &mut Progress<'_>,
) -> anyhow::Result<()> {
    progress.check_cancel()?;
    let path = cfg.deploy_probe_path.clone();
    if path.is_empty() {
        return Ok(());
    }
    progress
        .log(
            DeployStatus::Deploying,
            &format!("probe: HEAD {path} against the staged generation\n"),
        )
        .await?;
    let client = void_migrate::MigrationClient::staged(
        staged_invoke_target(cello, staged),
        proxy_token.unwrap_or_default().to_string(),
    );
    let timeout = Duration::from_secs(cfg.deploy_probe_timeout_s.max(1));
    match client.probe_staged(&path, timeout).await {
        Ok(status) => {
            progress
                .log(
                    DeployStatus::Deploying,
                    &format!("probe: staged generation answered HEAD {path} with {status}\n"),
                )
                .await?;
            Ok(())
        }
        Err(void_migrate::ProbeError::Http { status, .. }) => {
            anyhow::bail!(
                "staged generation failed its probe (HTTP {status}): previous version still serving"
            )
        }
        // No live fleet means no old version is serving (a first deploy, a
        // stopped or an asleep app): there is nothing to protect, and
        // `cello invoke` cannot reach a node that does not exist. Activate.
        // Every other transport failure still fails closed.
        Err(void_migrate::ProbeError::Transport { message })
            if message.contains("no node leases") =>
        {
            progress
                .log(
                    DeployStatus::Deploying,
                    "probe: no live fleet to probe (first deploy or parked); activating\n",
                )
                .await?;
            Ok(())
        }
        Err(void_migrate::ProbeError::Transport { message }) => {
            anyhow::bail!(
                "staged generation failed its probe (transport failure: {}): previous version still serving",
                void_migrate::one_line(&message)
            )
        }
        Err(void_migrate::ProbeError::TooLarge { message }) => {
            anyhow::bail!(
                "staged generation failed its probe (response too large: {}): previous version still serving",
                void_migrate::one_line(&message)
            )
        }
        Err(other) => {
            anyhow::bail!(
                "staged generation failed its probe ({other}): previous version still serving"
            )
        }
    }
}

/// Activate the staged generation after a successful staged migrate: the
/// deploy step resumes first, so an activate failure is reported under
/// `deploy` instead of the finished `migrate` step.
async fn activate_after_staged_migrate(
    pool: &SqlitePool,
    app: &App,
    target: &DeployTarget,
    cello: &void_cohost::CelloDeploy<'_>,
    staged: void_cohost::StagedFleet,
    progress: &mut Progress<'_>,
) -> anyhow::Result<void_cohost::FleetDeployStats> {
    progress
        .step("deploy", DeployStatus::Deploying, "cello activate")
        .await?;
    progress.commit_cancel()?;
    void_cohost::activate_staged(pool, &app.id, target.environment_id(), cello, staged).await
}

/// Run a Void app's D1 migrations through the new generation's in-worker
/// endpoints (`host/void_migrate.rs`): protocol v2 where the worker
/// advertises it (negotiated against the pushed tree's `db/migrations`), the
/// legacy endpoint for older sqlite runtimes, and a loud refusal for
/// Postgres/MySQL (Hyperdrive, which Noite does not run). Runs against this
/// target's own fleet, so a preview migrates its own D1 and never
/// production's. Every failure fails the deploy; applied migrations stay
/// applied (forward-only). This is the post-activation delivery — a first
/// deploy, or a redeploy no staged invoke could reach; redeploys run the
/// same protocol staged, through [`migrate_void_app_staged`].
async fn migrate_void_app(inputs: MigrateInputs<'_, '_, '_>) -> anyhow::Result<()> {
    let mut inputs = inputs;
    let app_id = inputs.app.id.clone();
    let environment_id = inputs.target.environment_id().map(str::to_string);
    let sha = inputs.commit_sha.to_string();
    if migrations_already_applied(&app_id, environment_id.as_deref(), &sha, inputs.progress).await?
    {
        return Ok(());
    }
    // The health gate above was the readiness probe, so a fleet that answers
    // it answers this too.
    let setup = begin_migrate(&mut inputs, "D1 migrations via the new worker").await?;
    let fleet_port = match inputs.target.environment() {
        Some(env) => env.listen_port,
        None => inputs.app.listen_port,
    };
    let Some(port) = fleet_port else {
        if setup.files.is_empty() {
            inputs
                .progress
                .log(DeployStatus::Deploying, "migrate: no migrations to run\n")
                .await?;
            return Ok(());
        }
        anyhow::bail!(
            "cannot run {} migration(s): the fleet has no listen port to reach the worker on",
            setup.files.len()
        );
    };
    let client = void_migrate::MigrationClient::new(
        void_migrate::migration_http_client(),
        format!("http://{}:{}", inputs.cfg.caddy_upstream_host, port),
        setup.proxy_token,
    );
    let fleet = fleet_label(inputs.app, inputs.target);
    let deployment_id = inputs
        .progress
        .id
        .clone()
        .unwrap_or_else(|| inputs.commit_sha.to_string());
    let scope_key = match inputs.target.environment() {
        Some(env) => crate::host::credentials::Scope::environment(env).key(),
        None => crate::host::credentials::Scope::app(inputs.app).key(),
    };
    let recover = LockRecoverCtx {
        pool: inputs.pool,
        cfg: inputs.cfg,
        cello_bin: inputs.cfg.cello_bin.as_str(),
        bucket: inputs.target.bucket(inputs.app),
        endpoint: inputs.cfg.s3_endpoint.as_str(),
        region: inputs.cfg.aws_region.as_str(),
        scope_key,
        app_id: &inputs.app.id,
        deploy_root: inputs.deploy_root,
    };
    drive_migration_protocol(
        inputs.progress,
        &fleet,
        &setup.files,
        &client,
        inputs.deploy_root,
        &deployment_id,
        Some(&recover),
    )
    .await?;
    crate::deployment_target::record_migration_done(
        inputs.pool,
        &app_id,
        environment_id.as_deref(),
        &sha,
        &deployment_id,
    )
    .await?;
    Ok(())
}
/// Run a non-Void app's D1 `migrations_dir` through Cello's own migrator
/// (`cello d1 migrations apply`, wrangler semantics: ordered `NNNN_name.sql`
/// files from `migrations_dir` — default `migrations` — tracked in a
/// `d1_migrations` table so each file applies once, each file in its own
/// transaction), once per D1 binding in the deploy root's config. Runs
/// against this target's own fleet — the deploy's bucket (the environment's
/// own bucket for a preview, the app's for production) with the target's
/// scoped store credentials — so a preview migrates its own D1 and never
/// production's, and never another tenant's or the control D1. Migration SQL
/// comes from the pushed tree only, and only `cello d1` ever runs it.
/// Every failure fails the deploy: call this between stage and activate on a
/// redeploy (nothing activates, so the previous generation keeps serving),
/// or after adoption on a first deploy (no previous generation to protect).
/// Applied migrations stay applied (forward-only): a rollback to an older sha
/// never un-applies or re-applies — already-applied rows are skipped — it
/// only applies what is pending. The deploy log names each applied migration.
async fn migrate_tenant_d1(
    cfg: &Config,
    cello: &void_cohost::CelloDeploy<'_>,
    scope_key: &str,
    deploy_root: &Path,
    progress: &mut Progress<'_>,
) -> anyhow::Result<()> {
    let app_id = progress.app_id.to_string();
    let environment_id = progress.environment_id.clone();
    let marker_sha = progress.sha.clone().filter(|sha| !sha.is_empty());
    if let Some(sha) = marker_sha.as_deref() {
        if migrations_already_applied(&app_id, environment_id.as_deref(), sha, progress).await? {
            return Ok(());
        }
    }
    // Fresh store env at migration time, not the deploy's pre-stage one: the
    // fleet's operator token is minted while the fleet starts (after the
    // stage), and `cello d1` authenticates to the node with it — a pre-stage
    // env has no token and the node refuses with "operator authentication
    // required". Extras the stage carries (the container platform) ride
    // along; the fresh token wins over the stale one. The
    // bucket/endpoint/region ride the staged invocation shape as before, so
    // the SQL still lands in the tenant's own D1 only.
    let env_owned = s3::cello_cli_env(cfg, scope_key);
    let mut env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    for (key, value) in cello.env {
        if !env.iter().any(|(existing, _)| existing == key) {
            env.push((key, value));
        }
    }
    let root = deploy_root.to_path_buf();
    let bindings = tokio::task::spawn_blocking(move || tenant_d1::collect_d1_bindings(&root))
        .await
        .map_err(|e| anyhow::anyhow!("migration collection failed: {}", e))??;
    if bindings.is_empty() {
        return Ok(());
    }
    progress
        .step(
            "migrate",
            DeployStatus::Deploying,
            "D1 migrations via cello",
        )
        .await?;
    let mut any_dir = false;
    for binding in &bindings {
        // Vetted before Cello ever reads it: the canonical dir stays under
        // the deploy root and no entry is a symlink, so Cello cannot be
        // aimed at host or other-tenant SQL. The tree is runner-owned and
        // immutable from stage through activate (tenant sandboxes are done,
        // the uid reclaimed, and the deploy holds the per-app claim), so the
        // vetted target cannot be swapped between this check and Cello's own
        // re-resolution of `PROJECT/migrations_dir`.
        let Some(dir) = tenant_d1::resolve_migrations_dir(deploy_root, binding)? else {
            continue;
        };
        if tenant_d1::collect_migration_files(&dir)?.is_empty() {
            continue;
        }
        any_dir = true;
        let before = tenant_d1_applied_names(cello, &env, deploy_root, binding)
            .await
            .unwrap_or_default();
        tenant_d1_apply(cello, &env, deploy_root, binding).await?;
        let after = tenant_d1_applied_names(cello, &env, deploy_root, binding)
            .await
            .unwrap_or_default();
        let before_set: std::collections::HashSet<&str> =
            before.iter().map(String::as_str).collect();
        let mut applied: Vec<&str> = after
            .iter()
            .map(String::as_str)
            .filter(|name| !before_set.contains(name))
            .collect();
        applied.sort();
        if applied.is_empty() {
            progress
                .log(
                    DeployStatus::Deploying,
                    &format!(
                        "migrate: D1 `{}`: no pending migrations\n",
                        binding.database_name
                    ),
                )
                .await?;
        } else {
            let names = applied
                .iter()
                .map(|name| format!("{:?}", name))
                .collect::<Vec<_>>()
                .join(", ");
            progress
                .log(
                    DeployStatus::Deploying,
                    &format!(
                        "migrate: D1 `{}`: applied {}\n",
                        binding.database_name, names
                    ),
                )
                .await?;
        }
    }
    if !any_dir {
        progress
            .log(DeployStatus::Deploying, "migrate: no migrations to run\n")
            .await?;
    }
    if let Some(sha) = marker_sha.as_deref() {
        let done_id = progress.id.clone().unwrap_or_else(|| sha.to_string());
        crate::deployment_target::record_migration_done(
            progress.pool,
            &app_id,
            environment_id.as_deref(),
            sha,
            &done_id,
        )
        .await?;
    }
    Ok(())
}

/// One `cello d1 migrations apply DATABASE PROJECT` against this target's own
/// fleet. The project is the deploy root Cello just staged (its config
/// carries the binding's `migrations_dir`); the bucket/endpoint/region and
/// store credentials ride the same invocation shape as the stage, so the SQL
/// lands in the tenant's own D1 only. A missing migrations directory is the
/// caller's to skip (never invoked); anything Cello refuses — bad SQL, a
/// numeric-prefix violation, an escaping `migrations_dir` — fails the deploy
/// here with Cello's own message.
async fn tenant_d1_apply(
    cello: &void_cohost::CelloDeploy<'_>,
    env: &[(&str, &str)],
    deploy_root: &Path,
    binding: &tenant_d1::TenantD1Binding,
) -> anyhow::Result<()> {
    let Some(project) = deploy_root.to_str() else {
        anyhow::bail!("deploy root is not valid UTF-8: {}", deploy_root.display());
    };
    let args = [
        "d1",
        "migrations",
        "apply",
        binding.database_name.as_str(),
        project,
        "--bucket",
        cello.bucket,
        "--endpoint",
        cello.endpoint,
        "--region",
        cello.region,
    ];
    crate::host::exec::run_cmd(
        cello.cello_bin,
        &args,
        None,
        env,
        std::time::Duration::from_secs(120),
    )
    .await
    .map(|_| ())
    .map_err(|e| anyhow::anyhow!("D1 `{}` migrations failed: {:#}", binding.database_name, e))
}

/// Names already recorded in the binding's bookkeeping table (empty when the
/// table or database does not exist yet — a first deploy, not a failure).
async fn tenant_d1_applied_names(
    cello: &void_cohost::CelloDeploy<'_>,
    env: &[(&str, &str)],
    deploy_root: &Path,
    binding: &tenant_d1::TenantD1Binding,
) -> anyhow::Result<Vec<String>> {
    if !tenant_d1::is_plain_identifier(&binding.migrations_table) {
        anyhow::bail!(
            "d1 database {:?} has a `migrations_table` that is not a plain identifier: {:?}",
            binding.database_name,
            binding.migrations_table
        );
    }
    let Some(project) = deploy_root.to_str() else {
        anyhow::bail!("deploy root is not valid UTF-8: {}", deploy_root.display());
    };
    let sql = format!(
        "SELECT \"name\" FROM \"{}\" ORDER BY \"name\"",
        binding.migrations_table
    );
    let args = [
        "d1",
        "execute",
        binding.database_name.as_str(),
        "--command",
        sql.as_str(),
        "--json",
        project,
        "--bucket",
        cello.bucket,
        "--endpoint",
        cello.endpoint,
        "--region",
        cello.region,
    ];
    let out = match crate::host::exec::run_cmd(
        cello.cello_bin,
        &args,
        None,
        env,
        std::time::Duration::from_secs(30),
    )
    .await
    {
        Ok(out) => out,
        Err(_) => return Ok(Vec::new()),
    };
    let mut names = Vec::new();
    for line in out.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(name) = value.get("name").and_then(serde_json::Value::as_str) {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// Largest seed file the preview auto-seed executes inline: `cello d1
/// execute` takes the statements as one `--command` argument, so a bigger
/// fixture fails loudly instead of being silently truncated by argv limits.
const PREVIEW_SEED_MAX_BYTES: usize = 1024 * 1024;

/// Preview auto-seed (stack spec §6.1): after a preview target's migrations
/// apply, run the repo-level synthetic seed file (`noite.seed.sql`, or the
/// configured `seed_sql`) against each of the target's own D1 databases,
/// so reviewers never land on an empty database. Seeds once per fresh preview
/// database (stamped on the environment row): redeploys skip it, so a
/// fixed-PK seed cannot break the second deploy. Production targets never
/// seed; a missing seed file (or a target with no D1 bindings) is a quiet
/// skip with a log line. A seed failure fails the deploy loudly — like a
/// migration failure — with nothing activated.
async fn seed_preview_after_migrate(
    cfg: &Config,
    cello: &void_cohost::CelloDeploy<'_>,
    scope_key: &str,
    deploy_root: &Path,
    src_dir: &Path,
    target: &DeployTarget,
    progress: &mut Progress<'_>,
) -> anyhow::Result<()> {
    let Some(target_env) = target.environment() else {
        return Ok(());
    };
    // Seed once per fresh preview database: the stamp survives redeploys, so
    // a fixed-PK seed file cannot break the second deploy. Only a fresh
    // environment row (new storage) seeds again.
    if let Some(fresh) = db::get_environment(progress.pool, &target_env.id).await? {
        if let Some(stamped) = fresh.seeded_at.as_deref() {
            progress
                .log(
                    DeployStatus::Deploying,
                    &format!("seed: already applied at {stamped}, skipping\n"),
                )
                .await?;
            return Ok(());
        }
    }
    let Some(seed) = crate::host::reconcile::preview_seed_sql(src_dir, None) else {
        progress
            .log(DeployStatus::Deploying, "seed: none (no noite.seed.sql)\n")
            .await?;
        return Ok(());
    };
    let sql = tokio::fs::read(&seed)
        .await
        .map_err(|e| anyhow::anyhow!("seed file {} unreadable: {e:#}", seed.display()))?;
    if sql.len() > PREVIEW_SEED_MAX_BYTES {
        anyhow::bail!(
            "seed file {} is {} bytes (limit {PREVIEW_SEED_MAX_BYTES}): split the fixture",
            seed.display(),
            sql.len()
        );
    }
    let sql = String::from_utf8(sql)
        .map_err(|_| anyhow::anyhow!("seed file {} is not UTF-8", seed.display()))?;
    if sql.trim().is_empty() {
        progress
            .log(DeployStatus::Deploying, "seed: none (empty seed file)\n")
            .await?;
        return Ok(());
    }
    // Fresh store env at seed time, like the migrate apply: the operator
    // token is minted while the fleet starts, and extras ride the staged
    // invocation shape so the SQL lands in the tenant's own D1 only.
    let env_owned = s3::cello_cli_env(cfg, scope_key);
    let mut env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    for (key, value) in cello.env {
        if !env.iter().any(|(existing, _)| existing == key) {
            env.push((key, value));
        }
    }
    let root = deploy_root.to_path_buf();
    let bindings = tokio::task::spawn_blocking(move || tenant_d1::collect_d1_bindings(&root))
        .await
        .map_err(|e| anyhow::anyhow!("seed binding collection failed: {e}"))??;
    if bindings.is_empty() {
        progress
            .log(DeployStatus::Deploying, "seed: none (no D1 bindings)\n")
            .await?;
        return Ok(());
    }
    let Some(project) = deploy_root.to_str() else {
        anyhow::bail!("deploy root is not valid UTF-8: {}", deploy_root.display());
    };
    for binding in &bindings {
        let args = [
            "d1",
            "execute",
            binding.database_name.as_str(),
            "--command",
            sql.as_str(),
            "--json",
            project,
            "--bucket",
            cello.bucket,
            "--endpoint",
            cello.endpoint,
            "--region",
            cello.region,
        ];
        crate::host::exec::run_cmd(
            cello.cello_bin,
            &args,
            None,
            &env,
            std::time::Duration::from_secs(120),
        )
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "preview seed of D1 `{}` failed: {:#}",
                binding.database_name,
                e
            )
        })?;
        progress
            .log(
                DeployStatus::Deploying,
                &format!(
                    "seed: D1 `{}`: applied {}\n",
                    binding.database_name,
                    seed.display()
                ),
            )
            .await?;
    }
    db::environments::mark_environment_seeded(progress.pool, &target_env.id).await?;
    Ok(())
}

/// How many `pre-<deploy_id>` snapshots one production fleet keeps under
/// `fleets/<slug>/snapshots/`; older ones are deleted after the new upload.
pub(crate) const PRE_MIGRATION_SNAPSHOT_KEEP: usize = 5;

/// Whether the pushed tree carries Void migrations the staged protocol would
/// apply (`db/migrations/*.sql` beside the source — `seed.sql` excluded, like
/// the protocol's own collect). Blocking tree I/O runs off the async
/// workers, like the other reads in this pipeline. An unreadable tree fails
/// closed: the caller refuses to activate rather than migrate blind.
async fn has_pending_void_migrations(src_dir: &Path) -> anyhow::Result<bool> {
    let src = src_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let dir = void_migrate::resolve_migrations_dir(&src)?;
        Ok(!void_migrate::collect_migrations(&dir)?.is_empty())
    })
    .await
    .map_err(|e| anyhow::anyhow!("migration collection failed: {}", e))?
}

/// Whether the pushed tree carries tenant D1 migrations Cello would apply:
/// any declared binding whose `migrations_dir` holds at least one `*.sql`
/// file. Same fail-closed contract as the Void detector above.
async fn has_pending_tenant_migrations(deploy_root: &Path) -> anyhow::Result<bool> {
    let root = deploy_root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        for binding in tenant_d1::collect_d1_bindings(&root)? {
            let Some(dir) = tenant_d1::resolve_migrations_dir(&root, &binding)? else {
                continue;
            };
            if !tenant_d1::collect_migration_files(&dir)?.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await
    .map_err(|e| anyhow::anyhow!("migration collection failed: {}", e))?
}

/// The fail-before-activate gate for an unreachable staged migrate: pending
/// files fail the deploy here with nothing activated — the previous
/// generation keeps serving, a first deploy stays unrouted — instead of
/// serving the new code on the old schema. With an empty tree there is
/// nothing the staged endpoint would apply, so the deploy logs the fallback
/// and the post-activation delivery below runs, as before.
async fn refuse_staged_unavailable(
    progress: &mut Progress<'_>,
    pending: bool,
    error: &anyhow::Error,
) -> anyhow::Result<()> {
    if pending {
        anyhow::bail!(
            "migrate: staged invoke unavailable ({error:#}); refusing to activate with pending migrations (the previous generation keeps serving; redeploy to retry)"
        );
    }
    progress
        .log(
            DeployStatus::Deploying,
            &format!("migrate: staged fleet unavailable ({error:#}); migrating after activation\n"),
        )
        .await
}

/// The S3 key of one database's dump inside its deploy's snapshot dir
/// (`fleets/<slug>/snapshots/pre-<deploy_id>/`, SPEC §3.2). The database
/// name is tenant-controlled, so only identifier characters survive — a `/`
/// or `..` flattens to `_` instead of escaping the snapshot dir.
pub(crate) fn snapshot_object_key(slug: &str, deploy_id: &str, database_name: &str) -> String {
    format!(
        "fleets/{slug}/snapshots/pre-{deploy_id}/{}.sql",
        sanitize_snapshot_name(database_name)
    )
}

/// Identifier characters survive; everything else (including `/` and `..`)
/// flattens to `_`. Never empty, so the key always names a file.
pub(crate) fn sanitize_snapshot_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        "_".to_string()
    } else {
        safe
    }
}

/// The D1 bindings to snapshot: bindings with pending tenant migration
/// files, or — when the tenant dirs are empty but `db/migrations` is
/// pending — every declared binding, since those are the databases the
/// worker's staged protocol mutates. Empty when nothing is pending (no
/// snapshot) or when no D1 is declared at all (nothing to snapshot).
fn plan_snapshot_bindings(
    deploy_root: &Path,
    src_dir: &Path,
) -> anyhow::Result<Vec<tenant_d1::TenantD1Binding>> {
    let bindings = tenant_d1::collect_d1_bindings(deploy_root)?;
    let mut pending = Vec::new();
    for binding in &bindings {
        let Some(dir) = tenant_d1::resolve_migrations_dir(deploy_root, binding)? else {
            continue;
        };
        if !tenant_d1::collect_migration_files(&dir)?.is_empty() {
            pending.push(binding.clone());
        }
    }
    if !pending.is_empty() {
        return Ok(pending);
    }
    let void_dir = void_migrate::resolve_migrations_dir(src_dir)?;
    if void_migrate::collect_migrations(&void_dir)?.is_empty() {
        return Ok(Vec::new());
    }
    Ok(bindings)
}
/// Where a redeploy's D1 migrations run. The staged migrate invokes the new
/// worker on the live node through `cello invoke`, so the live worker must
/// declare every database about to be migrated — proven live by experiments
/// E1/E2 (both fail the staged invoke with `D1_ERROR: route RPC
/// __D1Database …` when the live version never bound the database: the D1
/// route has no store behind it until the new worker runs, which only
/// activation provisions). Either divert holds the route (503 Starting)
/// across activate→reload→migrate→publish instead. An empty database list
/// (no D1 declared) always stages: the delivery is a no-op log.
#[derive(Debug, PartialEq, Eq)]
enum StagedDelivery {
    /// The live worker binds every migrating database (or nothing
    /// migrates): migrate against the staged generation before activation.
    Staged,
    /// The live version is static/asset-only (no `main`): hold the target's
    /// route (its hosts answer 503 Starting), activate, reload onto the new
    /// generation, then migrate against that reloaded fleet before the
    /// route publish. Public traffic never reaches the new worker
    /// unmigrated: the old static site is replaced by 503s for the window,
    /// never by new code on an old schema.
    DivertStatic,
    /// The live worker never bound one of the migrating databases: the same
    /// held-route divert as `DivertStatic` (503 Starting during
    /// activate→reload→migrate→publish, restore the old pins on failure),
    /// because the staged invoke has no D1 route for that database. The
    /// deploy log names the databases and the brief unavailability.
    DivertUnbound(Vec<String>),
    /// Refuse the deploy with the message: the live state cannot prove a
    /// worker/D1 route at all (missing or unparsable config). The previous
    /// generation keeps serving.
    Refuse(String),
}

/// Decide where this redeploy's D1 migrations run: `Staged` when the live
/// worker can run them, `DivertStatic` when the live version is static,
/// `DivertUnbound` when the live worker never bound a migrating database, or
/// `Refuse` with an actionable message otherwise. Both diverts hold the
/// route (503 Starting) across activate→reload→migrate→publish and restore
/// pins on failure, so new code never serves on an old schema. Remediation
/// for a refusal names itself: deploy the binding with no pending migrations
/// first (so a missing live config is re-recorded), then redeploy with the
/// migrations.
fn decide_staged_delivery(
    live_config_json: Option<&str>,
    migrating_dbs: &[String],
) -> StagedDelivery {
    if migrating_dbs.is_empty() {
        return StagedDelivery::Staged;
    }
    let quoted_dbs = quoted(&migrating_dbs.iter().map(String::as_str).collect::<Vec<_>>());
    let Some(raw) = live_config_json else {
        return StagedDelivery::Refuse(format!(
            "no recorded live config proves the live worker binds {quoted_dbs}; refusing to activate with pending migrations (deploy the binding with no pending migrations first, then redeploy)"
        ));
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return StagedDelivery::Refuse(format!(
            "the recorded live config does not parse, so nothing proves the live worker binds {quoted_dbs}; refusing to activate with pending migrations (deploy the binding with no pending migrations first to re-record the live config, then redeploy)"
        ));
    };
    if value
        .get("main")
        .and_then(serde_json::Value::as_str)
        .is_none()
    {
        return StagedDelivery::DivertStatic;
    }
    let live_dbs: HashSet<&str> = value
        .get("d1_databases")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|entry| {
                    entry
                        .get("database_name")
                        .and_then(serde_json::Value::as_str)
                })
                .collect()
        })
        .unwrap_or_default();
    let missing: Vec<&str> = migrating_dbs
        .iter()
        .map(String::as_str)
        .filter(|db| !live_dbs.contains(db))
        .collect();
    if missing.is_empty() {
        return StagedDelivery::Staged;
    }
    StagedDelivery::DivertUnbound(missing.iter().map(|name| name.to_string()).collect())
}
/// The serving generation's pins (`SCRIPT=VERSION` rows `cello versions
/// --json` marks `current`) plus the script ingress serves (the lease row's
/// `serving.script_name`). Reactivating exactly these restores the previous
/// version after a diverted deploy fails.
fn parse_serving_pins(
    stdout: &str,
    staged_primary: &str,
) -> anyhow::Result<(Vec<(String, String)>, String)> {
    let mut pins: Vec<(String, String)> = Vec::new();
    let mut lease_primary: Option<String> = None;
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let row: serde_json::Value = serde_json::from_str(line)
            .with_context(|| format!("parse cello versions row: {line:?}"))?;
        if row.get("current").and_then(serde_json::Value::as_bool) == Some(true) {
            let script = row
                .get("script")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    anyhow::anyhow!("cello versions row marks current without a script: {line:?}")
                })?;
            let version = row
                .get("version")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    anyhow::anyhow!("cello versions row marks current without a version: {line:?}")
                })?;
            pins.push((script.to_string(), version.to_string()));
        }
        if lease_primary.is_none() {
            if let Some(name) = row
                .get("serving")
                .and_then(|serving| serving.get("script_name"))
                .and_then(serde_json::Value::as_str)
            {
                lease_primary = Some(name.to_string());
            }
        }
    }
    if pins.is_empty() {
        anyhow::bail!("cello versions --json reports no serving (current) version; refusing to divert without restorable pins");
    }
    // The lease names what ingress serves now (authoritative across a script
    // rename); otherwise the new primary when it names a serving script
    // (the same-name redeploy), else the only serving script. Anything else
    // is ambiguous: bail rather than reactivate the wrong pointer.
    let primary = lease_primary
        .filter(|name| pins.iter().any(|(script, _)| script == name))
        .or_else(|| {
            pins.iter()
                .any(|(script, _)| script == staged_primary)
                .then(|| staged_primary.to_string())
        })
        .or_else(|| {
            let mut scripts = pins.iter().map(|(script, _)| script.as_str()).collect::<Vec<_>>();
            scripts.sort();
            scripts.dedup();
            (scripts.len() == 1).then(|| scripts[0].to_string())
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "cello versions --json names no unambiguous ingress script; refusing to divert without a restorable primary"
            )
        })?;
    Ok((pins, primary))
}

/// Capture the serving generation's pins before a diverted activate moves
/// the pointer: a post-activate failure reactivates exactly these. Runs
/// `cello versions --json` against this target's own bucket (read-only: no
/// pointer moves, nothing serves), with the deploy's bucket/region/operator
/// env like every other cello invocation here.
async fn capture_serving_pins(
    cello: &void_cohost::CelloDeploy<'_>,
    staged_primary: &str,
) -> anyhow::Result<(Vec<(String, String)>, String)> {
    let args = [
        "versions",
        "--json",
        "--bucket",
        cello.bucket,
        "--endpoint",
        cello.endpoint,
        "--region",
        cello.region,
    ];
    let env: Vec<(&str, &str)> = cello.env.to_vec();
    let output = exec::run_cmd_output(
        cello.cello_bin,
        &args,
        None,
        &env,
        std::time::Duration::from_secs(30),
    )
    .await?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let preview: String = detail.chars().take(500).collect();
        anyhow::bail!("cello versions --json failed: {}", preview.trim());
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|e| anyhow::anyhow!("cello versions output is not UTF-8: {e}"))?;
    parse_serving_pins(&stdout, staged_primary)
}

/// One step of a diverted-deploy abort, in restore order. The order is the
/// contract: reactivate the old pins before reloading (so the reload runs
/// the restored generation), and release the route hold before pushing (so
/// the push republishes the restored route instead of another 503).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum DivertRestoreStep {
    ReactivateOldPins,
    ReloadFleet,
    ReleaseHold,
    PushRoutes,
}

/// The abort plan: the full restore when pins were captured (the activate
/// moved the pointer), or just unhold + push when nothing activated yet (a
/// capture or activate failure leaves the old generation serving).
fn divert_restore_plan(has_old_pins: bool) -> Vec<DivertRestoreStep> {
    if has_old_pins {
        vec![
            DivertRestoreStep::ReactivateOldPins,
            DivertRestoreStep::ReloadFleet,
            DivertRestoreStep::ReleaseHold,
            DivertRestoreStep::PushRoutes,
        ]
    } else {
        vec![
            DivertRestoreStep::ReleaseHold,
            DivertRestoreStep::PushRoutes,
        ]
    }
}
/// Everything a diverted-deploy abort borrows, grouped so the restore is
/// one call (nine loose parameters would need a lint exception, which the
/// repo does not add).
struct DivertAbort<'a, 'b> {
    pool: &'a SqlitePool,
    cfg: &'a Config,
    procs: &'a ProcMap,
    logs: &'a LogState,
    app: &'a App,
    target: &'a DeployTarget,
    cello: &'a void_cohost::CelloDeploy<'a>,
    old_pins: &'a Option<(Vec<(String, String)>, String)>,
    hold: &'a mut crate::host::edge_table::RouteHold,
    progress: &'a mut Progress<'b>,
}

/// Run the restore plan after a diverted deploy fails past the hold:
/// reactivate the captured pins, reload the fleet onto them, release the
/// hold, and push the restored route — then answer with the original
/// failure. A failed reactivate is fail-closed: the later steps are
/// skipped, the memory hold is kept (never released onto the new,
/// unmigrated generation), and the persisted hold row stays — the target
/// answers 503 until a redeploy recovers it (a restart reactivates the
/// same pins). Same-app deploys serialize on the app
/// claim, so no newer generation can own the pointer while this runs.
/// Whether one restore step still runs after an earlier failure: a failed
/// reactivate fails the abort closed (no later step may open the route onto
/// the new, unmigrated generation); any other failed step still runs the
/// rest, so a failed push never strands the hold.
fn abort_step_runs(reactivate_failed: bool, step: DivertRestoreStep) -> bool {
    !reactivate_failed || step == DivertRestoreStep::ReactivateOldPins
}
async fn abort_diverted_deploy(
    abort: DivertAbort<'_, '_>,
    failure: anyhow::Error,
) -> anyhow::Error {
    let mut reactivate_failed = false;
    let mut restore_error: Option<anyhow::Error> = None;
    for step in divert_restore_plan(abort.old_pins.is_some()) {
        if !abort_step_runs(reactivate_failed, step) {
            continue;
        }
        let outcome: anyhow::Result<()> = match step {
            DivertRestoreStep::ReactivateOldPins => {
                let (pins, primary) = abort
                    .old_pins
                    .as_ref()
                    .expect("the plan reactivates only with captured pins");
                // Best-effort: a failed log line must never skip the
                // reactivate it announces.
                let _ = abort
                    .progress
                    .log(
                        DeployStatus::Deploying,
                        "migrate failed: reactivating the previous version\n",
                    )
                    .await;
                void_cohost::cello_activate(abort.cello, pins, primary)
                    .await
                    .map(|_| ())
            }
            DivertRestoreStep::ReloadFleet => match abort.target.environment() {
                Some(env) => {
                    if let Err(e) = supervisor::ensure_environment_fleet(
                        abort.pool,
                        abort.cfg,
                        abort.procs,
                        abort.logs,
                        env,
                    )
                    .await
                    {
                        Err(e)
                    } else {
                        supervisor::reload_environment_fleet(env)
                            .await
                            .fail_deploy_on_failed(&supervisor::env_fleet_key(
                                &env.app_slug,
                                &env.label,
                            ))
                            .map(|_| ())
                    }
                }
                None => {
                    if let Err(e) = supervisor::ensure_fleet(
                        abort.pool,
                        abort.cfg,
                        abort.procs,
                        abort.logs,
                        abort.app,
                    )
                    .await
                    {
                        Err(e)
                    } else {
                        supervisor::reload_fleet(abort.app)
                            .await
                            .fail_deploy_on_failed(&abort.app.slug)
                            .map(|_| ())
                    }
                }
            },
            DivertRestoreStep::ReleaseHold => {
                abort.hold.release();
                Ok(())
            }
            DivertRestoreStep::PushRoutes => {
                let pushed = crate::host::edge_table::push_routes(abort.pool, abort.cfg).await;
                // The restored route published: the persisted hold can go —
                // the memory hold released in the step before, so a crash
                // from here on rebuilds the table open, onto the restored
                // generation. A failed push keeps the row; the next boot
                // reactivates the pins again.
                if pushed.is_ok() {
                    clear_divert_hold_row(abort.pool, abort.app, abort.target).await;
                }
                pushed.map(|_| ())
            }
        };
        if let Err(e) = outcome {
            if step == DivertRestoreStep::ReactivateOldPins {
                // Fail closed: the pointer may not have moved back, so no
                // later step may run — reloading would load the new
                // generation, and releasing + pushing would serve it
                // unmigrated. Keep the memory hold (disarm the guard so its
                // drop cannot release it) and the persisted row: the target
                // answers 503 until a redeploy recovers it — the next boot
                // reactivates the same pins.
                reactivate_failed = true;
                abort.hold.keep();
            }
            tracing::warn!(step = ?step, error = %format!("{e:#}"), "diverted-deploy restore step failed");
            let _ = abort
                .progress
                .log(
                    DeployStatus::Deploying,
                    &format!("restore step {step:?} failed: {e:#}\n"),
                )
                .await;
            if restore_error.is_none() {
                restore_error = Some(e);
            }
        }
    }
    if reactivate_failed {
        let e = restore_error.expect("a failed reactivate records its error");
        return anyhow::anyhow!(
            "{failure:#} (restoring the previous version failed: {e:#}; the route stays held (503) until a redeploy recovers it — a restart reactivates the same last good pins)"
        );
    }
    match restore_error {
        Some(e) => anyhow::anyhow!(
            "{failure:#} (restoring the previous version also failed: {e:#}; the previous generation may not be serving — redeploy to recover)"
        ),
        None => anyhow::anyhow!("{failure:#} (the previous version keeps serving; redeploy to retry)"),
    }
}
/// The pins a divert restores on failure: the persisted row's (the last
/// good generation) when one exists, else `None` — telling the caller to
/// capture the current pointer and record a fresh row. A divert starting on
/// a row never captures and never overwrites it: the pointer may already be
/// the failed generation, and recording would lose the last good one.
async fn inherited_divert_pins(
    pool: &SqlitePool,
    hold_key: &str,
) -> anyhow::Result<Option<(Vec<(String, String)>, String)>> {
    match crate::deployment_target::get_divert_hold(pool, hold_key).await {
        Ok(Some(row)) => {
            let pins: Vec<(String, String)> =
                serde_json::from_str(&row.pins_json).with_context(|| {
                    "migrate: the persisted route hold pins do not parse; refusing to divert blind"
                })?;
            Ok(Some((pins, row.primary_script)))
        }
        Ok(None) => Ok(None),
        Err(e) => {
            anyhow::bail!(
                "migrate: reading the persisted route hold failed ({e:#}); refusing to divert blind"
            );
        }
    }
}
/// What an activate failure does with the hold: a deploy that created the
/// hold releases it (its row names pins captured before its own activate,
/// and nothing moved before that). A deploy that inherited the hold instead
/// restores the row's pins fail-closed — the pointer may have moved onto a
/// new, unmigrated generation, so releasing would open the route onto it.
/// Without a divert there is no hold and no pins, and the caller releases
/// (a no-op) as before.
fn activate_failure_restores_inherited_hold(
    divert_hold_created: bool,
    route_hold: &Option<crate::host::edge_table::RouteHold>,
    old_pins: &Option<(Vec<(String, String)>, String)>,
) -> bool {
    !divert_hold_created && route_hold.is_some() && old_pins.is_some()
}
/// The in-memory hold key for one deploy target: production names its app
/// id, a preview environment its environment id. One mapping for every
/// hold, re-hold and release site, so a successful publish clears exactly
/// the hold its deploy set.
fn held_target_for(app: &App, target: &DeployTarget) -> crate::host::edge_table::HeldTarget {
    match target.environment() {
        Some(env) => crate::host::edge_table::HeldTarget::Env(env.id.clone()),
        None => crate::host::edge_table::HeldTarget::App(app.id.clone()),
    }
}
/// One persisted divert hold per held target: `app:<id>` for production,
/// `env:<id>` for a preview environment.
fn divert_hold_key(app: &App, target: &DeployTarget) -> String {
    match target.environment() {
        Some(env) => format!("env:{}", env.id),
        None => format!("app:{}", app.id),
    }
}

/// Delete the persisted hold row when the memory hold releases: a row
/// surviving to boot names the last good pins the sweep must reactivate.
/// Best-effort (the deploy already succeeded or already failed); a surviving
/// row is harmless — the boot sweep treats it as an interrupted divert.
async fn clear_divert_hold_row(pool: &SqlitePool, app: &App, target: &DeployTarget) {
    if let Err(e) =
        crate::deployment_target::clear_divert_hold(pool, &divert_hold_key(app, target)).await
    {
        tracing::warn!(error = %format!("{e:#}"), "diverted-deploy hold row clear failed");
    }
}

/// Close the legacy deploy rows and Void event streams of target attempts the
/// boot orphan sweep just failed. Without this a restart after the staged
/// migrations (before activation) leaves the linked `deploy` row `deploying`
/// for a full stall budget and the Void CLI's event stream with no terminal
/// event; the attempt is already `failed` and retryable, so the cleanup makes
/// the whole deploy end failed-and-retryable consistently.
pub async fn recover_orphaned_deployments(
    pool: &SqlitePool,
    orphaned: &[crate::deployment_target::OrphanSweep],
) {
    let mut candidates: Vec<crate::deployment_target::OrphanSweep> = orphaned.to_vec();
    // A crash after sweep_orphaned_attempts committed and before this
    // cleanup finished leaves rows the sweep now skips (they are already
    // failed). Reselect them by the sweep's error prefix so the next boot
    // finishes the same guarded, repeat-safe cleanup.
    match crate::deployment_target::failed_orphan_attempts(pool).await {
        Ok(rows) => candidates.extend(rows),
        Err(e) => tracing::warn!(
            error = %e,
            "orphan recovery: failed-attempt rescan failed"
        ),
    }
    let mut seen = std::collections::HashSet::new();
    let mut closed = Vec::new();
    for orphan in &candidates {
        if !seen.insert(orphan.deployment_id.as_str()) {
            continue;
        }
        if let Some(deploy_id) = orphan.deploy_id.as_deref() {
            match db::close_orphaned_deploy(pool, deploy_id, &orphan.error).await {
                Ok(Some(target)) => closed.push(target),
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    error = %e,
                    deployment = %orphan.deployment_id,
                    deploy = %deploy_id,
                    "orphan recovery: legacy deploy row close failed"
                ),
            }
        }
        crate::api::void_platform::drive::append_orphaned_error_event(
            pool,
            &orphan.deployment_id,
            &orphan.error,
        )
        .await;
    }
    if !closed.is_empty() {
        crate::host::auto_deploy::note_stalled(pool, &closed).await;
    }
}

/// Boot recovery for diverted flips: every persisted hold names the last
/// good pins (the pointer may already be on a never-migrated generation),
/// so reactivate them before the first tick rebuilds the edge table. A
/// failed reactivate re-holds the route in memory and keeps the row: the
/// app answers 503 Starting instead of serving unmigrated code, and the
/// next deploy inherits the still-recorded pins and either migrates or
/// restores. Best-effort throughout: a failure here must never fail the boot.
pub(crate) async fn restore_interrupted_diverts(pool: &SqlitePool, cfg: &Config) {
    let holds = match crate::deployment_target::list_divert_holds(pool).await {
        Ok(holds) => holds,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "interrupted-divert restore: hold list failed");
            return;
        }
    };
    for hold in &holds {
        restore_interrupted_divert(pool, cfg, hold).await;
    }
}

/// Restore one persisted hold: reactivate its pins, re-holding the route
/// when the reactivate fails. Reactivating pins that already serve is
/// harmless, so this runs whenever a row exists — not only with an
/// in-flight attempt left.
async fn restore_interrupted_divert(
    pool: &SqlitePool,
    cfg: &Config,
    hold: &crate::deployment_target::DivertHold,
) {
    let Some(app) = db::get_app(pool, &hold.app_id).await.unwrap_or(None) else {
        tracing::warn!(app = %hold.app_id, "interrupted-divert restore: app gone, clearing the hold row");
        let _ = crate::deployment_target::clear_divert_hold(pool, &hold.hold_key).await;
        return;
    };
    let target = match &hold.environment_id {
        Some(env_id) => match db::get_environment(pool, env_id).await.unwrap_or(None) {
            Some(env) => DeployTarget::Environment(Box::new(env)),
            None => {
                tracing::warn!(env = %env_id, "interrupted-divert restore: environment gone, clearing the hold row");
                let _ = crate::deployment_target::clear_divert_hold(pool, &hold.hold_key).await;
                return;
            }
        },
        None => DeployTarget::Production,
    };
    let pins: Vec<(String, String)> = match serde_json::from_str(&hold.pins_json) {
        Ok(pins) => pins,
        Err(e) => {
            tracing::warn!(error = %e, "interrupted-divert restore: pins do not parse, keeping the hold for a redeploy");
            rehold_interrupted_divert(&app, &target);
            return;
        }
    };
    let scope_key = match &target {
        DeployTarget::Production => crate::host::credentials::Scope::app(&app).key(),
        DeployTarget::Environment(env) => crate::host::credentials::Scope::environment(env).key(),
    };
    let bucket = target.bucket(&app);
    let env_owned = crate::host::s3::cello_cli_env(cfg, &scope_key);
    let container_platform = format!("linux/{}", go_arch(std::env::consts::ARCH));
    let mut env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    env.push(("CELLO_CONTAINER_PLATFORM", container_platform.as_str()));
    let cello = crate::host::void_cohost::CelloDeploy {
        cello_bin: cfg.cello_bin.as_str(),
        env: &env,
        bucket: bucket.as_str(),
        endpoint: cfg.s3_endpoint.as_str(),
        region: cfg.aws_region.as_str(),
        timeout: std::time::Duration::from_secs(120),
        sourcemap: None,
    };
    match crate::host::void_cohost::cello_activate(&cello, &pins, &hold.primary_script).await {
        Ok(_) => {
            tracing::info!(hold = %hold.hold_key, "interrupted-divert restore: reactivated the previous version");
            let _ = crate::deployment_target::clear_divert_hold(pool, &hold.hold_key).await;
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "interrupted-divert restore: reactivate failed, keeping the hold for a redeploy");
            rehold_interrupted_divert(&app, &target);
        }
    }
}

/// Re-assert a restore-failed divert's route hold in memory so the first
/// tick's table build keeps answering 503 Starting (never the unmigrated
/// generation) until a redeploy re-diverts and recovers.
fn rehold_interrupted_divert(app: &App, target: &DeployTarget) {
    crate::host::edge_table::hold_target(held_target_for(app, target));
}

/// Release a diverted deploy's route hold and push the restored table: for
/// failures before the activate moved the pointer (capture/activate), where
/// there is nothing to reactivate. Best-effort: the original failure stays
/// the deploy's story.
async fn release_divert_hold(
    pool: &SqlitePool,
    cfg: &Config,
    hold: &mut Option<crate::host::edge_table::RouteHold>,
    progress: &mut Progress<'_>,
    app: &App,
    target: &DeployTarget,
) {
    if let Some(mut held) = hold.take() {
        held.release();
    }
    clear_divert_hold_row(pool, app, target).await;
    if let Err(e) = crate::host::edge_table::push_routes(pool, cfg).await {
        tracing::warn!(error = %format!("{e:#}"), "diverted-deploy hold release push failed");
        let _ = progress
            .log(
                DeployStatus::Deploying,
                &format!("route release push failed: {e:#} (the next tick retries)\n"),
            )
            .await;
    }
}

/// The D1 databases the new generation declares. Activation provisions
/// them, so a database the live version never bound does not exist until
/// the activate below — and the staged invoke has no D1 route for it
/// (`D1_ERROR: route RPC __D1Database …`), which is why the decision above
/// diverts (static live, or a live worker missing the database) instead of
/// staging. Upload-sourced trees never carry migration files beside the
/// worker (they
/// ride inside the bundle the worker itself applies), so the pending-files
/// plan would stay empty here and never divert: declaration is the signal.
/// Blocking I/O, off the async workers like the other tree reads in this
/// pipeline.
async fn migrating_d1_databases(deploy_root: &Path) -> anyhow::Result<Vec<String>> {
    let root = deploy_root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        Ok::<_, anyhow::Error>(
            tenant_d1::collect_d1_bindings(&root)?
                .iter()
                .map(|binding| binding.database_name.clone())
                .collect(),
        )
    })
    .await
    .map_err(|e| anyhow::anyhow!("migration planning failed: {}", e))?
}

/// One `cello d1 export DATABASE --output PATH PROJECT` against this
/// target's own fleet: the same bucket/endpoint/region invocation shape as
/// the migrate apply, so the dump reads the tenant's own D1 only.
async fn export_d1_database(
    cello: &void_cohost::CelloDeploy<'_>,
    env: &[(&str, &str)],
    deploy_root: &Path,
    binding: &tenant_d1::TenantD1Binding,
    out: &Path,
) -> anyhow::Result<()> {
    let (Some(project), Some(output)) = (deploy_root.to_str(), out.to_str()) else {
        anyhow::bail!("deploy root or snapshot path is not valid UTF-8");
    };
    let args = [
        "d1",
        "export",
        binding.database_name.as_str(),
        "--output",
        output,
        project,
        "--bucket",
        cello.bucket,
        "--endpoint",
        cello.endpoint,
        "--region",
        cello.region,
    ];
    crate::host::exec::run_cmd(
        cello.cello_bin,
        &args,
        None,
        env,
        std::time::Duration::from_secs(300),
    )
    .await
    .map(|_| ())
    .map_err(|e| {
        anyhow::anyhow!(
            "D1 `{}` pre-migration snapshot export failed: {:#}",
            binding.database_name,
            e
        )
    })
}

/// Whether the binding's database exists yet: a `SELECT 1` through `cello
/// d1 execute`, refused the same way the export would be. A first deploy
/// has no database until the migrations apply, so an unreachable export
/// against a missing database skips the snapshot instead of failing it.
async fn d1_database_exists(
    cello: &void_cohost::CelloDeploy<'_>,
    env: &[(&str, &str)],
    deploy_root: &Path,
    binding: &tenant_d1::TenantD1Binding,
) -> bool {
    let Some(project) = deploy_root.to_str() else {
        return false;
    };
    let sql = "SELECT 1";
    let args = [
        "d1",
        "execute",
        binding.database_name.as_str(),
        "--command",
        sql,
        "--json",
        project,
        "--bucket",
        cello.bucket,
        "--endpoint",
        cello.endpoint,
        "--region",
        cello.region,
    ];
    crate::host::exec::run_cmd(
        cello.cello_bin,
        &args,
        None,
        env,
        std::time::Duration::from_secs(30),
    )
    .await
    .is_ok()
}

/// Everything the pre-migration snapshot borrows, grouped like
/// [`MigrateInputs`] so the delivery stays a plain function.
struct SnapshotInputs<'a, 'b, 'c> {
    cfg: &'a Config,
    scope_key: &'a str,
    app: &'a App,
    target: &'a DeployTarget,
    deploy_id: &'a str,
    deploy_root: &'a Path,
    src_dir: &'a Path,
    progress: &'b mut Progress<'c>,
}

/// Pre-migration D1 snapshots (SPEC §3.2, gate 2): whenever Migrating would
/// apply pending files on a production target, export every affected D1
/// database to `fleets/<slug>/snapshots/pre-<deploy_id>/` before applying
/// anything, keeping the last [`PRE_MIGRATION_SNAPSHOT_KEEP`] snapshots.
/// Previews migrate their own isolated D1 and never production's, so they
/// take no snapshot. Export and upload failures fail the deploy with nothing
/// activated — except a database that does not exist yet (a first deploy),
/// which has nothing to snapshot and is skipped loudly. Retention pruning is
/// best-effort hygiene after the snapshot lands: a store that will not list
/// or delete never fails the deploy it just protected.
async fn snapshot_production_d1_before_migrate(
    cello: &void_cohost::CelloDeploy<'_>,
    inputs: SnapshotInputs<'_, '_, '_>,
) -> anyhow::Result<()> {
    let SnapshotInputs {
        cfg,
        scope_key,
        app,
        target,
        deploy_id,
        deploy_root,
        src_dir,
        progress,
    } = inputs;
    if target.environment_id().is_some() {
        return Ok(());
    }
    let root = deploy_root.to_path_buf();
    let src = src_dir.to_path_buf();
    let to_export = tokio::task::spawn_blocking(move || plan_snapshot_bindings(&root, &src))
        .await
        .map_err(|e| anyhow::anyhow!("snapshot planning failed: {}", e))??;
    if to_export.is_empty() {
        return Ok(());
    }
    // Fresh store env at snapshot time, like the migrate apply: the fleet's
    // operator token is minted while the fleet boots (after the stage), and
    // `cello d1` authenticates to the node with it. Extras the stage
    // carries ride along; the fresh token wins over the stale one.
    let env_owned = s3::cello_cli_env(cfg, scope_key);
    let mut env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    for (key, value) in cello.env {
        if !env.iter().any(|(existing, _)| existing == key) {
            env.push((key, value));
        }
    }
    let tmp = std::env::temp_dir().join(format!("noite-snap-{deploy_id}"));
    tokio::fs::create_dir_all(&tmp).await?;
    let mut result: anyhow::Result<()> = Ok(());
    for binding in &to_export {
        if result.is_err() {
            break;
        }
        let out = tmp.join(format!(
            "{}.sql",
            sanitize_snapshot_name(&binding.database_name)
        ));
        if let Err(error) = export_d1_database(cello, &env, deploy_root, binding, &out).await {
            if d1_database_exists(cello, &env, deploy_root, binding).await {
                result = Err(error);
            } else {
                progress
                    .log(
                        DeployStatus::Deploying,
                        &format!(
                            "snapshot: D1 `{}` has no database yet; nothing to snapshot\n",
                            binding.database_name
                        ),
                    )
                    .await?;
            }
            continue;
        }
        let key = snapshot_object_key(&app.slug, deploy_id, &binding.database_name);
        if let Err(error) = s3::s3_cp_upload(cfg, &out, &key).await {
            result = Err(error).with_context(|| {
                format!(
                    "upload pre-migration snapshot for D1 `{}`",
                    binding.database_name
                )
            });
            continue;
        }
        progress
            .log(
                DeployStatus::Deploying,
                &format!("snapshot: D1 `{}` → {key}\n", binding.database_name),
            )
            .await?;
    }
    let _ = tokio::fs::remove_dir_all(&tmp).await;
    result?;
    prune_old_pre_migration_snapshots(cfg, &app.slug).await;
    Ok(())
}

/// Drop snapshot dirs past the retention bound, newest first by latest
/// object mtime. Best-effort: every failure is a warning, never a deploy
/// failure — the snapshot it would prune already landed.
pub(crate) async fn prune_old_pre_migration_snapshots(cfg: &Config, slug: &str) {
    let prefix = format!("fleets/{slug}/snapshots/");
    let listing = match s3::s3_list_prefix(cfg, &cfg.s3_bucket, &prefix).await {
        Ok(listing) => listing,
        Err(error) => {
            tracing::warn!("snapshot retention list failed: {error:#}");
            return;
        }
    };
    for dir in pre_migration_snapshot_dirs_to_prune(&listing, &prefix, PRE_MIGRATION_SNAPSHOT_KEEP)
    {
        if let Err(error) = s3::s3_rm_prefix(cfg, &cfg.s3_bucket, &dir).await {
            tracing::warn!("snapshot retention delete of {dir} failed: {error:#}");
        }
    }
}

/// The snapshot dirs to delete from an `s3_list_prefix` listing: groups of
/// `pre-<deploy_id>/` under `prefix`, newest first by latest object mtime,
/// everything past `keep`. Unparseable listings prune nothing (fail closed
/// toward keeping snapshots, never toward deleting them).
fn pre_migration_snapshot_dirs_to_prune(listing: &str, prefix: &str, keep: usize) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(listing) else {
        return Vec::new();
    };
    let Some(contents) = value.get("Contents").and_then(|c| c.as_array()) else {
        return Vec::new();
    };
    // (dir, latest LastModified): S3 stamps RFC 3339 UTC, so lexicographic
    // order is chronological order for one listing.
    let mut latest: Vec<(String, String)> = Vec::new();
    for item in contents {
        let key = item.get("Key").and_then(|k| k.as_str()).unwrap_or("");
        let Some(rest) = key.strip_prefix(prefix) else {
            continue;
        };
        let Some((dir, _)) = rest.split_once('/') else {
            continue;
        };
        if !dir.starts_with("pre-") {
            continue;
        }
        let mtime = item
            .get("LastModified")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        match latest.iter_mut().find(|(d, _)| d == dir) {
            Some((_, max)) => {
                if mtime > *max {
                    *max = mtime;
                }
            }
            None => latest.push((dir.to_string(), mtime)),
        }
    }
    latest.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    latest
        .into_iter()
        .skip(keep)
        .map(|(dir, _)| format!("{prefix}{dir}/"))
        .collect()
}

/// The fleet the staged work needs: a staged invoke (and the pre-migration
/// snapshot export) needs a live node to run on. Spawning here is the same
/// call the start step makes below — just earlier — so a stopped or asleep
/// (scale-to-zero) fleet wakes for the migrate, and a first deploy boots its
/// first node, before anything activates. The candidate is then available to
/// migrate without public traffic on it: the edge still routes the old
/// generation (or nothing on a first deploy) until the one activate. A fleet
/// that cannot boot serves nothing, so the caller either fails closed (with
/// pending migrations) or falls back to the post-activation delivery (with
/// an empty tree).
async fn ensure_prior_fleet_healthy(
    pool: &SqlitePool,
    cfg: &Config,
    procs: &ProcMap,
    logs: &LogState,
    app: &App,
    environment: Option<&Environment>,
) -> anyhow::Result<()> {
    match environment {
        Some(env) => {
            supervisor::ensure_environment_fleet(pool, cfg, procs, logs, env).await?;
        }
        None => {
            supervisor::ensure_fleet(pool, cfg, procs, logs, app).await?;
        }
    }
    let port = match environment {
        Some(env) => env.listen_port,
        None => app.listen_port,
    };
    let Some(port) = port else {
        anyhow::bail!("the prior fleet has no listen port for the staged migration");
    };
    let budget = std::time::Duration::from_secs(cfg.wake_timeout_s.max(1));
    if !crate::host::sleep::wait_healthy(cfg, port, budget).await {
        anyhow::bail!("prior fleet not healthy within {}s", cfg.wake_timeout_s);
    }
    Ok(())
}

/// The worker's warnings in one log write: the first 20 plus a count. One
/// write, not one per warning — warnings are tenant-controlled, and every
/// write is ~3 sqlite queries on the writer every app's deploys share.
async fn log_migrate_warnings(
    progress: &mut Progress<'_>,
    response: &void_migrate::MigrateResponse,
) -> anyhow::Result<()> {
    if response.warnings.is_empty() && response.warnings_dropped == 0 {
        return Ok(());
    }
    let mut text = String::new();
    for warning in response
        .warnings
        .iter()
        .take(void_migrate::MAX_LOGGED_WARNINGS)
    {
        text.push_str(&format!(
            "migrate: warning: {}\n",
            void_migrate::one_line(warning)
        ));
    }
    let rest = response
        .warnings
        .len()
        .saturating_sub(void_migrate::MAX_LOGGED_WARNINGS)
        + response.warnings_dropped;
    if rest > 0 {
        let noun = if rest == 1 { "warning" } else { "warnings" };
        text.push_str(&format!("migrate: ...and {} more {}\n", rest, noun));
    }
    progress.log(DeployStatus::Deploying, &text).await
}

/// The step's outcome line: applied and skipped counts with the quoted file
/// names (tenant-controlled, so Debug-quoted, never raw).
async fn log_migrate_outcome(
    progress: &mut Progress<'_>,
    response: &void_migrate::MigrateResponse,
) -> anyhow::Result<()> {
    let applied: Vec<&str> = response
        .migrations
        .iter()
        .filter(|migration| migration.is_applied())
        .map(|migration| migration.name.as_str())
        .collect();
    // v2 marks untouched migrations `skipped`; legacy entries carry no
    // status, so an un-applied one without an error counts as skipped
    // there. A failed entry never counts here — but failures never reach
    // this line.
    let skipped: Vec<&str> = response
        .migrations
        .iter()
        .filter(|migration| {
            migration.is_skipped()
                || (!migration.is_applied()
                    && migration.error.is_none()
                    && migration.status.is_none())
        })
        .map(|migration| migration.name.as_str())
        .collect();
    let mut line = format!(
        "migrate: applied {}, skipped {}",
        applied.len(),
        skipped.len()
    );
    let mut lists = Vec::new();
    if !applied.is_empty() {
        lists.push(format!("applied: {}", quoted(&applied)));
    }
    if !skipped.is_empty() {
        lists.push(format!("skipped: {}", quoted(&skipped)));
    }
    if response.migrations_dropped > 0 {
        lists.push(format!(
            "{} response entries past the cap are not listed",
            response.migrations_dropped
        ));
    }
    if !lists.is_empty() {
        line.push_str(&format!(" ({})", lists.join("; ")));
    }
    line.push('\n');
    progress.log(DeployStatus::Deploying, &line).await
}

/// Debug-quote each name (as required-secret names are quoted): no raw
/// tenant text into the log. Lists the first 20 with a count, and flattens
/// after quoting (Debug leaves U+2028/U+2029 raw, which would forge lines in
/// UIs that honor them).
fn quoted(names: &[&str]) -> String {
    let shown = names.len().min(void_migrate::MAX_LOGGED_MIGRATION_NAMES);
    let mut out = names[..shown]
        .iter()
        .map(|name| format!("{:?}", name))
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > shown {
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&format!("...and {} more", names.len() - shown));
    }
    void_migrate::one_line(&out)
}

/// Publish this run's route from the committed serving state: the fenced
/// activation above moved the serving pointer, and this re-reads it under
/// the push lock before marking and pushing. A generation that moved on in
/// between (a back-to-back activation won the race) refuses instead of
/// publishing a stale route — the newer generation owns the edge.
///
/// A published route owns the target: every success clears any memory and
/// persisted hold for it. A diverted deploy releases its hold before this
/// publish, so normally there is nothing to clear — but a re-held route (a
/// restore whose reactivate failed) or a divert row left behind by a path
/// that released memory without the row would otherwise pin the target at
/// 503 forever: only a later diverted deploy would release it, while a
/// staged or static next deploy serves fine but never clears the hold.
/// The memory hold releases before the push builds the table (so the
/// published table carries the target, not another 503); the persisted row
/// clears after the push succeeds (a failed push keeps the row, and the
/// next tick rebuilds the table open).
async fn publish_guarded_route(
    pool: &SqlitePool,
    cfg: &Config,
    app: &App,
    target: &DeployTarget,
    sha: &str,
    fence: &super::target_fence::TargetFence,
) -> anyhow::Result<()> {
    use crate::host::edge_table::{CommittedPublish, MarkLive, Pushed};
    crate::host::edge_table::release_target(&held_target_for(app, target));
    match crate::host::edge_table::publish_committed_target(
        pool,
        cfg,
        &fence.target_id,
        fence.generation,
        MarkLive {
            app_id: app.id.clone(),
            environment_id: target.environment_id().map(str::to_string),
            sha: sha.to_string(),
        },
    )
    .await?
    {
        CommittedPublish::Published(Pushed::Accepted | Pushed::Unreachable) => {
            clear_divert_hold_row(pool, app, target).await;
            Ok(())
        }
        CommittedPublish::Published(Pushed::Rejected(detail)) => {
            anyhow::bail!("the edge refused the route table: {detail}")
        }
        CommittedPublish::RefusedStale { .. } => {
            anyhow::bail!("deploy superseded: a newer generation won the target; not routing")
        }
        CommittedPublish::Unrouted => {
            anyhow::bail!("activation left no committed serving state; not routing")
        }
    }
}

/// Drop the build worktree after a successful deploy. Best-effort by contract:
/// a failure only leaks the tree until the next deploy replaces it.
async fn wipe_worktree(work: PathBuf) {
    let _ = tokio::fs::remove_dir_all(&work).await;
}

/// Fetch one bundle's sha into the app's bare mirror at `git_ref` and check
/// that ref out into the worktree. Production checks out `refs/heads/main`;
/// an environment checks out its own branch or hidden preview ref, so two
/// targets of one app share the mirror (and the serialized build) without
/// checking out each other's tree.
async fn materialize_bundle(
    cfg: &Config,
    app: &App,
    work: &Path,
    bundle_path: &Path,
    sha: &str,
    git_ref: &str,
) -> anyhow::Result<PathBuf> {
    let bare = exec::work_root(cfg)
        .join("repos")
        .join(format!("{}.git", app.slug));
    let src_dir = work.join("src");
    tokio::fs::create_dir_all(&bare).await?;
    tokio::fs::create_dir_all(&src_dir).await?;
    if !tokio::fs::try_exists(bare.join("HEAD")).await? {
        let Some(bare_arg) = bare.to_str() else {
            anyhow::bail!("bare mirror path is not valid UTF-8: {}", bare.display());
        };
        exec::run_cmd(
            "git",
            &["init", "--bare", bare_arg],
            Some(work),
            &[],
            Duration::from_secs(30),
        )
        .await?;
    }
    let refspec = format!("+{sha}:{git_ref}");
    let Some(bundle_arg) = bundle_path.to_str() else {
        anyhow::bail!("bundle path is not valid UTF-8: {}", bundle_path.display());
    };
    exec::run_cmd(
        "git",
        &[
            &format!("--git-dir={}", bare.display()),
            "fetch",
            bundle_arg,
            &refspec,
        ],
        Some(work),
        &[],
        Duration::from_secs(60),
    )
    .await?;
    let _ = tokio::fs::remove_dir_all(&src_dir).await;
    tokio::fs::create_dir_all(&src_dir).await?;
    source::checkout_into(&bare, git_ref, &src_dir).await?;
    Ok(src_dir)
}

/// One-shot release command from the tenant's wrangler config
/// (`"release": "bun run db:migrate"`), capped at 500 chars.
async fn release_cmd(src_dir: &Path) -> Option<String> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let Ok(text) = tokio::fs::read_to_string(src_dir.join(name)).await else {
            continue;
        };
        let Ok(v) = crate::host::storage::parse_wrangler(&text) else {
            continue;
        };
        if let Some(r) = v.get("release").and_then(|r| r.as_str()).map(str::trim) {
            if !r.is_empty() {
                return Some(r.chars().take(500).collect());
            }
        }
    }
    None
}

/// `root` resolved, proven to lie inside `src` (canonical), with no Wrangler
/// config in it that is a symlink.
pub(crate) fn contained_deploy_root(src: &Path, root: &Path) -> anyhow::Result<PathBuf> {
    let resolved = root.canonicalize()?;
    if !resolved.starts_with(src) {
        anyhow::bail!(
            "deploy root {} resolves outside the worktree",
            root.display()
        );
    }
    for name in ["wrangler.jsonc", "wrangler.json", "wrangler.toml"] {
        let is_link = std::fs::symlink_metadata(resolved.join(name))
            .is_ok_and(|m| m.file_type().is_symlink());
        if is_link {
            anyhow::bail!("{name} in the deploy root is a symlink; refusing to deploy it");
        }
    }
    Ok(resolved)
}

/// Wrangler's custom build (`"build": { "command": "…", "cwd": "…" }`).
#[derive(Debug, PartialEq)]
struct WranglerBuild {
    command: String,
    /// Relative to the project root; empty for the root itself.
    cwd: PathBuf,
}

/// `build.command` from the tenant's wrangler.json(c), capped at 500 chars.
/// A `cwd` must stay inside the project.
async fn wrangler_build(src_dir: &Path) -> anyhow::Result<Option<WranglerBuild>> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let Ok(text) = tokio::fs::read_to_string(src_dir.join(name)).await else {
            continue;
        };
        let Ok(v) = crate::host::storage::parse_wrangler(&text) else {
            continue;
        };
        return parse_wrangler_build(&v).map_err(|e| anyhow::anyhow!("{name}: {e}"));
    }
    Ok(None)
}

fn parse_wrangler_build(config: &serde_json::Value) -> anyhow::Result<Option<WranglerBuild>> {
    let Some(build) = config.get("build") else {
        return Ok(None);
    };
    let Some(command) = build.get("command").and_then(|c| c.as_str()).map(str::trim) else {
        return Ok(None);
    };
    if command.is_empty() {
        return Ok(None);
    }
    let cwd = PathBuf::from(build.get("cwd").and_then(|c| c.as_str()).unwrap_or(""));
    if !cwd.components().all(|c| {
        matches!(
            c,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    }) {
        anyhow::bail!("build.cwd must be a path inside the project");
    }
    Ok(Some(WranglerBuild {
        command: command.chars().take(500).collect(),
        cwd,
    }))
}

async fn read_package_json(src_dir: &Path) -> anyhow::Result<Option<serde_json::Value>> {
    let Ok(text) = tokio::fs::read_to_string(src_dir.join("package.json")).await else {
        return Ok(None);
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("package.json: {e}"))
}

/// A non-empty `scripts.build`.
fn has_build_script(package: &serde_json::Value) -> bool {
    package
        .get("scripts")
        .and_then(|s| s.get("build"))
        .and_then(|b| b.as_str())
        .is_some_and(|b| !b.trim().is_empty())
}

/// Config keys the runner consumes from the tenant's Wrangler file that
/// Cello does not accept: Noite's `release` and Wrangler's `build`.
const RUNNER_WRANGLER_KEYS: &[&str] = &["release", "build"];

/// Cloudflare-only config keys `cello deploy` refuses that the runner
/// translates away instead of failing the deploy:
/// - deployment-target metadata with no Noite equivalent: `observability`,
///   `upload_source_maps`, `workers_dev`, `preview_urls`, `previews`;
/// - `images` (Cloudflare Images), which Noite does not provide. The Worker
///   reads it as missing (`env.IMAGES` is `undefined`): an app that degrades
///   without it (Ember falls back to file previews) deploys and serves;
///   anything else fails at runtime, named in the deploy log — never silently.
///
/// `send_email`, `ai`, `version_metadata`, `limits` and `placement` are no
/// longer translated away: `send_email` and `ai` are mapped to Cello's native
/// bindings backed by the cohosted void-proxy, `version_metadata` is filled
/// from the deployment identity, and `placement` is validated and dropped as
/// a single-host no-op. Anything else Cello refuses still fails the deploy,
/// so a typo'd key can never silently lose a binding.
const CELLO_UNSUPPORTED_KEYS: &[&str] = &[
    "images",
    "observability",
    "upload_source_maps",
    "workers_dev",
    "preview_urls",
    "previews",
];

/// Map Wrangler-shaped `send_email` and `ai` declarations onto Cello's native
/// bindings. Cello requires the delivery/AI `service` to name the cohosted
/// script; Noite owns that script (`noite-void-proxy`), so an entry without a
/// service gets it and an entry naming a different service is refused. A
/// Wrangler `placement` is validated with Void's exact shape and dropped: a
/// single-host platform has nothing to place and the Worker semantics match
/// `mode: "off"`.
fn translate_platform_bindings(
    obj: &mut serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<bool> {
    let mut changed = false;
    if let Some(send_email) = obj.get_mut("send_email") {
        let entries = send_email
            .as_array_mut()
            .with_context(|| "wrangler config `send_email` must be an array of binding objects")?;
        for (index, entry) in entries.iter_mut().enumerate() {
            let entry = entry.as_object_mut().with_context(|| {
                format!("wrangler config `send_email[{index}]` must be an object")
            })?;
            if let Some(key) = entry.keys().find(|key| {
                !matches!(
                    key.as_str(),
                    "name"
                        | "destination_address"
                        | "allowed_destination_addresses"
                        | "allowed_sender_addresses"
                        | "service"
                )
            }) {
                anyhow::bail!(
                    "wrangler config `send_email[{index}]` declares `{key}`, which this platform does not support"
                );
            }
            if !entry
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(crate::api::void_platform::is_send_email_binding_name)
            {
                anyhow::bail!("wrangler config `send_email[{index}]` needs a valid string `name`");
            }
            match entry.get("service").and_then(serde_json::Value::as_str) {
                Some(service) if service == void_deploy::PROXY_SCRIPT_NAME => {}
                Some(service) => anyhow::bail!(
                    "wrangler config `send_email[{index}]` service {service:?} is platform-owned"
                ),
                None => {
                    entry.insert(
                        "service".into(),
                        serde_json::Value::String(void_deploy::PROXY_SCRIPT_NAME.to_string()),
                    );
                    changed = true;
                }
            }
        }
    }
    if let Some(ai) = obj.get_mut("ai") {
        let ai = ai
            .as_object_mut()
            .with_context(|| "wrangler config `ai` must be an object")?;
        if let Some(key) = ai
            .keys()
            .find(|key| !matches!(key.as_str(), "binding" | "service"))
        {
            anyhow::bail!(
                "wrangler config `ai` declares `{key}`, which this platform does not support"
            );
        }
        ai.get("binding")
            .and_then(serde_json::Value::as_str)
            .filter(|name| crate::api::void_platform::is_application_binding_name(name))
            .with_context(|| "wrangler config `ai` needs a valid string `binding`")?;
        match ai.get("service").and_then(serde_json::Value::as_str) {
            Some(service) if service == void_deploy::PROXY_SCRIPT_NAME => {}
            Some(service) => {
                anyhow::bail!("wrangler config `ai` service {service:?} is platform-owned")
            }
            None => {
                ai.insert(
                    "service".into(),
                    serde_json::Value::String(void_deploy::PROXY_SCRIPT_NAME.to_string()),
                );
                changed = true;
            }
        }
    }
    if let Some(placement) = obj.remove("placement") {
        let shape_ok = placement.as_object().is_some_and(|p| {
            p.get("mode")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|mode| matches!(mode, "smart" | "off"))
                && p.keys().all(|key| key == "mode" || key == "hint")
                && p.get("hint").is_none_or(serde_json::Value::is_string)
        });
        if !shape_ok {
            anyhow::bail!(
                "invalid manifest shape: placement must be {{ mode: \"smart\" | \"off\", hint?: string }}"
            );
        }
        changed = true;
    }
    Ok(changed)
}

/// Wrangler's default module rules (`DEFAULT_MODULE_RULES` in its bundle),
/// minus what Cello cannot express: Text for `**/*.txt`, `**/*.html` and
/// `**/*.sql`, Data for `**/*.bin`, CompiledWasm for `**/*.wasm`. Wrangler's
/// `**/*.wasm?module` is left out: Cello takes `**/*.<ext>` globs only and
/// refuses the whole deploy on any other shape. Cello honors declared `rules`
/// but ships no defaults, so a worker importing a text file would fail its
/// build; the runner injects these when the config names no `rules` of its
/// own.
fn wrangler_default_module_rules() -> serde_json::Value {
    serde_json::json!([
        { "type": "Text", "globs": ["**/*.txt", "**/*.html", "**/*.sql"] },
        { "type": "Data", "globs": ["**/*.bin"] },
        { "type": "CompiledWasm", "globs": ["**/*.wasm"] },
    ])
}

/// Translate `dir`'s wrangler.json(c) for `cello deploy`: drop
/// runner-consumed and Cloudflare-only keys (answering the translated
/// Cloudflare-only keys for the deploy log), and inject Wrangler's default
/// module rules when the config names none. A file is rewritten only when it
/// needs one of those; comments in a .jsonc are dropped then.
///
/// The rewrite runs as the runner, so a config that is a symlink is refused
/// rather than followed: a tenant tree could otherwise point it at any JSON
/// object the runner can write and have it rewritten. No tenant process is
/// left to swap the file after this check (the worktree was taken back).
async fn strip_runner_keys(dir: &Path) -> anyhow::Result<(Vec<String>, bool)> {
    let mut dropped = Vec::new();
    let mut rules_added = false;
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let path = dir.join(name);
        match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) if meta.file_type().is_symlink() => {
                anyhow::bail!("{name} is a symlink; refusing to deploy it");
            }
            Ok(_) => {}
            Err(_) => continue,
        }
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        let Some((stripped, names, added)) = translate_wrangler_config(&text)? else {
            continue;
        };
        for name in names {
            if !dropped.contains(&name) {
                dropped.push(name);
            }
        }
        rules_added |= added;
        tokio::fs::write(&path, stripped).await?;
    }
    Ok((dropped, rules_added))
}

/// `strip_runner_keys` against the instance accepted-config-keys allowlist
/// (stack spec §4.6): keys outside the allowlist fail the deploy with the
/// key named, before anything stages.
/// Refuse a wrangler config that uses a key outside the instance
/// allowlist, naming the first offender Outer-style
/// (`unknown wrangler key "ai_gateway"`). Runner-consumed keys always
/// pass: Noite strips them itself during translation.
fn check_accepted_keys(value: &serde_json::Value, allowed: &[String]) -> anyhow::Result<()> {
    let Some(obj) = value.as_object() else {
        anyhow::bail!("wrangler config must be a JSON object");
    };
    for key in obj.keys() {
        if RUNNER_WRANGLER_KEYS.contains(&key.as_str()) {
            continue;
        }
        if !allowed.iter().any(|k| k == key) {
            anyhow::bail!("unknown wrangler key {key:?}");
        }
    }
    Ok(())
}

/// `strip_runner_keys` against the instance accepted-config-keys allowlist
/// (stack spec §4.6): keys outside the allowlist fail the deploy with the
/// key named, before anything stages. Runner-consumed keys (`release`,
/// `build`) always pass — Noite strips them itself just below.
async fn strip_runner_keys_checked(
    dir: &Path,
    allowed: &[String],
) -> anyhow::Result<(Vec<String>, bool)> {
    // Validate before translating: the runner's own keys are permitted
    // here and stripped during translation, so a tenant key they shadow
    // can never smuggle a binding past the gate.
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let path = dir.join(name);
        if tokio::fs::symlink_metadata(&path)
            .await
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            anyhow::bail!("{name} is a symlink; refusing to deploy it");
        }
        let Ok(text) = tokio::fs::read_to_string(&path).await else {
            continue;
        };
        let Ok(value) = crate::host::storage::parse_wrangler(&text) else {
            continue;
        };
        check_accepted_keys(&value, allowed)?;
    }
    strip_runner_keys(dir).await
}

/// The runner's arch as a container platform suffix for
/// `CELLO_CONTAINER_PLATFORM`. Unknown arches pass through (Go names most
/// like Rust does).
fn go_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// The config translated for `cello deploy`: runner-consumed and
/// Cloudflare-only keys removed (the latter answered for the deploy log),
/// plus Wrangler's default module rules when the config names none (answered
/// alongside) — or `None` when the config needs no translation at all.
fn translate_wrangler_config(text: &str) -> anyhow::Result<Option<(String, Vec<String>, bool)>> {
    let mut value = crate::host::storage::parse_wrangler(text)?;
    let Some(obj) = value.as_object_mut() else {
        return Ok(None);
    };
    let mut changed = false;
    for key in RUNNER_WRANGLER_KEYS {
        changed |= obj.remove(*key).is_some();
    }
    let mut dropped = Vec::new();
    for key in CELLO_UNSUPPORTED_KEYS {
        if obj.remove(*key).is_some() {
            dropped.push((*key).to_string());
            changed = true;
        }
    }
    changed |= translate_platform_bindings(obj)?;
    // Cello refuses `rules` next to `no_bundle` (the files deploy as-is, so
    // there is nothing to apply them to): inject only for bundled configs.
    let no_bundle = obj.get("no_bundle").and_then(serde_json::Value::as_bool) == Some(true);
    let mut rules_added = false;
    if !no_bundle && !obj.contains_key("rules") {
        obj.insert("rules".to_string(), wrangler_default_module_rules());
        rules_added = true;
        changed = true;
    }
    if !changed {
        return Ok(None);
    }
    Ok(Some((
        serde_json::to_string_pretty(&value)?,
        dropped,
        rules_added,
    )))
}

/// The `cf` CLI config (https://github.com/cloudflare/cf).
const CF_CONFIG: &str = "cloudflare.config.ts";
const CF_CONFIG_CONVERTER: &str = include_str!("cf-config.mjs");

/// A Wrangler config at the root of `dir` or in its build output.
async fn has_wrangler_config(dir: &Path) -> anyhow::Result<bool> {
    for name in [
        "wrangler.jsonc",
        "wrangler.json",
        "wrangler.toml",
        "dist/wrangler.json",
        build_output::DEPLOY_REDIRECT,
    ] {
        if tokio::fs::try_exists(dir.join(name)).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Fill Cello's host-supplied `version_metadata` fields for the deploy root's
/// config. Wrangler/Void configs may carry only `{ "binding": "..." }` (or
/// omit the fields entirely); Cello requires `id`, `tag` and `timestamp`. The
/// id is the deployment id this run serves, the tag is the config's existing
/// tag (empty when absent), and the timestamp is the deployment's creation
/// time in RFC 3339. A config without `version_metadata` is left untouched.
fn fill_version_metadata(
    deploy_root: &Path,
    deployment_id: &str,
    created_at: &str,
) -> anyhow::Result<bool> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let path = deploy_root.join(name);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut value = crate::host::storage::parse_wrangler(&text)?;
        let Some(obj) = value.as_object_mut() else {
            continue;
        };
        let Some(version) = obj.get_mut("version_metadata") else {
            return Ok(false);
        };
        let meta = version
            .as_object_mut()
            .with_context(|| "config `version_metadata` must be an object")?;
        if let Some(key) = meta
            .keys()
            .find(|key| !matches!(key.as_str(), "binding" | "id" | "tag" | "timestamp"))
        {
            anyhow::bail!("config `version_metadata` declares `{key}`, which cello does not model");
        }
        let binding = meta
            .get("binding")
            .and_then(serde_json::Value::as_str)
            .filter(|binding| !binding.is_empty())
            .with_context(|| "config `version_metadata` has no `binding`")?
            .to_string();
        let tag = meta
            .get("tag")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let next = serde_json::json!({
            "binding": binding,
            "id": deployment_id,
            "tag": tag,
            "timestamp": created_at,
        });
        if !meta
            .get("id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| id == deployment_id)
            || meta.get("tag").and_then(serde_json::Value::as_str) != Some(tag.as_str())
            || meta.get("timestamp").and_then(serde_json::Value::as_str) != Some(created_at)
        {
            *version = next;
            build_output::write_fresh(&path, &serde_json::to_string_pretty(&value)?)?;
            return Ok(true);
        }
        return Ok(false);
    }
    Ok(false)
}

/// Prepare the cohosted proxy runtime for a deploy. A Void app gets the
/// runner-owned config merge (identity vars, `__VOID_PROXY`, `ISR_CACHE`)
/// and its token; a native app that declares `ai`/`send_email` gets only
/// the proxy's token (for the proxy script's own env) and its config is
/// left untouched. Returns the proxy token and an optional deploy log line.
#[allow(clippy::too_many_arguments)]
async fn prepare_proxy_runtime(
    pool: &SqlitePool,
    app: &crate::models::App,
    environment: Option<&crate::models::Environment>,
    environment_id: Option<&str>,
    deploy_root: &Path,
    worker_settings: &[(String, String)],
    email_domain: Option<&str>,
    settings_label: &str,
    has_sandbox: bool,
    void_app: bool,
    proxies_runtime: bool,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    if !proxies_runtime {
        return Ok((None, None));
    }
    if !void_app {
        let (token, minted) =
            void_deploy::ensure_proxy_token(pool, &app.id, environment_id).await?;
        let line = minted.then(|| {
            "void: minted the fleet's __VOID_PROXY_TOKEN (stored in Settings → Environment; redeploying reuses it)\n"
                .to_string()
        });
        return Ok((Some(token), line));
    }
    let merged = void_deploy::merge_void_root(
        pool,
        app,
        environment,
        &void_deploy::VoidMergeCtx {
            deploy_root,
            settings: worker_settings,
            email_domain,
            settings_label,
            sandbox: has_sandbox,
        },
    )
    .await?;
    Ok(match merged {
        Some((stats, token)) => (Some(token), Some(stats.log_line(settings_label))),
        None => (None, None),
    })
}

/// Whether the deploy root's config declares Node-bridged `ai` or
/// `send_email` bindings backed by the cohosted proxy, so a native
/// wrangler-style app gets the same proxy script as a Void app.
fn config_uses_void_proxy(deploy_root: &Path) -> anyhow::Result<bool> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let path = deploy_root.join(name);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let value = crate::host::storage::parse_wrangler(&text)?;
        let uses = value.get("ai").is_some_and(|ai| {
            ai.get("service").and_then(serde_json::Value::as_str)
                == Some(void_deploy::PROXY_SCRIPT_NAME)
        }) || value
            .get("send_email")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|entries| {
                entries.iter().any(|entry| {
                    entry.get("service").and_then(serde_json::Value::as_str)
                        == Some(void_deploy::PROXY_SCRIPT_NAME)
                })
            });
        return Ok(uses);
    }
    Ok(false)
}

/// The config `cello deploy` uploads, as JSON, for the storage views: a
/// generated or built config is not in the pushed source they otherwise read.
async fn effective_config(deploy_root: &Path) -> Option<String> {
    for name in ["wrangler.jsonc", "wrangler.json"] {
        let Ok(text) = tokio::fs::read_to_string(deploy_root.join(name)).await else {
            continue;
        };
        let value = crate::host::storage::parse_wrangler(&text).ok()?;
        return serde_json::to_string(&value).ok();
    }
    None
}

async fn find_deploy_root(dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    for name in ["wrangler.jsonc", "wrangler.json", "wrangler.toml"] {
        if tokio::fs::try_exists(dir.join(name)).await? {
            return Ok(Some(dir.to_path_buf()));
        }
    }
    if tokio::fs::try_exists(dir.join("dist/wrangler.json")).await? {
        return Ok(Some(dir.join("dist")));
    }
    let mut rd = tokio::fs::read_dir(dir).await?;
    while let Some(ent) = rd.next_entry().await? {
        if !ent.file_type().await?.is_dir() {
            continue;
        }
        let name = ent.file_name();
        let name = name.to_string_lossy();
        // A dependency's own Wrangler file is never the app's.
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        if let Some(found) = Box::pin(find_deploy_root(&ent.path())).await? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)] // deploy_app's deps; same rationale
pub async fn deploy_tip(
    pool: &SqlitePool,
    cfg: &Config,
    procs: &ProcMap,
    logs: &LogState,
    deploying: &Deploying,
    app: App,
    target: DeployTarget,
    tip: TipBundle,
) {
    if target
        .last_deploy_sha(&app)
        .as_deref()
        .is_some_and(|s| sha_same(s, &tip.sha))
    {
        return;
    }
    // The one chokepoint every automatic deploy passes: the push fast path,
    // the fallback sweep and any future caller. An explicit deploy calls
    // `deploy_app` directly, so the operator can always override a pause.
    match crate::host::auto_deploy::for_target(pool, &app.id, target.environment_id()).await {
        Ok(auto) if auto.blocks(&tip.sha) => {
            tracing::info!(
                slug = %app.slug,
                sha = %&tip.sha[..12.min(tip.sha.len())],
                "automatic deploy paused"
            );
            return;
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(slug = %app.slug, error = %e, "auto deploy state"),
    }
    deploy_app(
        pool,
        cfg,
        procs,
        logs,
        deploying,
        app,
        target,
        &tip.key,
        Some(&tip.sha),
        DeployTrigger::Tip,
        None,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::{
        abort_step_runs, activate_after_staged_migrate, ci_cache_volume,
        ci_cache_volume_install_prefix, ci_cache_volume_prefix, ci_container_budgets,
        contained_deploy_root, convert_failure_detail, d1_first_row, dead_lock_reclaimable,
        decide_staged_delivery, divert_restore_plan, export_d1_database, failure_summary, go_arch,
        has_build_script, has_pending_tenant_migrations, has_pending_void_migrations,
        log_migrate_warnings, measured_stage_ms, migrate_void_app, migrate_void_app_staged,
        migration_deployment_closed, migration_holder_id_valid, migration_lock_stale,
        parse_serving_pins, parse_wrangler_build, pre_migration_snapshot_dirs_to_prune,
        probe_staged_generation, quoted, refuse_probe_miss, refuse_staged_unavailable,
        run_builder_steps, sanitize_snapshot_name, seed_preview_after_migrate, snapshot_object_key,
        snapshot_production_d1_before_migrate, translate_wrangler_config, wipe_worktree, BuildLog,
        BuildStageClock, DeployTarget, DeployTrigger, DivertRestoreStep, HeavyGate, HeavyPriority,
        MigrateInputs, Progress, Sandbox, SnapshotInputs, StagedDelivery, MAX_BUILD_STAGE_MS,
        PRE_MIGRATION_SNAPSHOT_KEEP,
    };
    use crate::models::DeployStatus;
    use serde_json::json;
    use std::time::Duration;

    /// A builder log that records nothing: the measurement tests care only
    /// about the stopwatch and the step outcome.
    struct NullLog;

    #[async_trait::async_trait]
    impl BuildLog for NullLog {
        async fn step(&mut self, _step: &'static str, _detail: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn log(&mut self, _text: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn output(&mut self, _out: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn builder_sandbox(cache: &std::path::Path) -> Sandbox<'_> {
        Sandbox {
            uid: None,
            gid: None,
            env: &[],
            cache: Some(cache),
            cgroup: None,
        }
    }

    /// The builder stopwatch measures only an actual tenant step: a tree with
    /// nothing to build (or a config rejected before the first step) yields
    /// unknown, while a step that ran and failed is measured — not dropped
    /// and not replaced by queue/activation time.
    #[tokio::test]
    async fn builder_stage_measures_only_the_tenant_steps() {
        let cfg = crate::config::config_for_tests();
        let work = crate::testutil::TempDir::new("noite-stage-work");
        let cache = crate::testutil::TempDir::new("noite-stage-cache");

        // No CI, no package manager, no build command: no builder step ran,
        // so there is nothing to measure and nothing built.
        let empty = crate::testutil::TempDir::new("noite-stage-empty");
        let mut log = NullLog;
        let mut clock = BuildStageClock::default();
        let built = run_builder_steps(
            &cfg,
            "stage-empty",
            empty.path(),
            work.path(),
            &builder_sandbox(cache.path()),
            None,
            None,
            &mut log,
            &mut clock,
        )
        .await
        .expect("an empty tree is not a build failure");
        assert!(!built);
        assert_eq!(
            clock.elapsed_ms(),
            None,
            "no builder step must not report 0"
        );

        // A build command that runs and fails: the actual elapsed time is
        // measured even though the stage failed.
        let failing = crate::testutil::TempDir::new("noite-stage-failing");
        std::fs::write(
            failing.path().join("wrangler.json"),
            r#"{"name":"a","build":{"command":"exit 7"}}"#,
        )
        .unwrap();
        let mut log = NullLog;
        let mut clock = BuildStageClock::default();
        run_builder_steps(
            &cfg,
            "stage-failing",
            failing.path(),
            work.path(),
            &builder_sandbox(cache.path()),
            None,
            None,
            &mut log,
            &mut clock,
        )
        .await
        .expect_err("exit 7 fails the stage");
        assert!(
            clock.elapsed_ms().is_some(),
            "a failed builder step is still measured"
        );

        // A config rejected before any step (build cwd escapes the tree) is
        // unknown: the clock never started.
        let rejected = crate::testutil::TempDir::new("noite-stage-rejected");
        std::fs::write(
            rejected.path().join("wrangler.json"),
            r#"{"name":"a","build":{"command":"true","cwd":"../up"}}"#,
        )
        .unwrap();
        let mut log = NullLog;
        let mut clock = BuildStageClock::default();
        run_builder_steps(
            &cfg,
            "stage-rejected",
            rejected.path(),
            work.path(),
            &builder_sandbox(cache.path()),
            None,
            None,
            &mut log,
            &mut clock,
        )
        .await
        .expect_err("an escaping build cwd is rejected");
        assert_eq!(
            clock.elapsed_ms(),
            None,
            "pre-build rejection is unknown, never 0"
        );
    }

    /// The CI path starts the stopwatch on the engine's first validated
    /// `StepStarted`, not before `run_with_events`: an allowed workflow whose
    /// step runs and fails is measured, while an image the allowlist rejects
    /// (a pre-run refusal that emits no event) stays unknown.
    #[tokio::test]
    async fn ci_measures_a_failed_step_but_not_a_rejected_run() {
        let work = crate::testutil::TempDir::new("noite-ci-work");
        let cache = crate::testutil::TempDir::new("noite-ci-cache");

        let run = crate::testutil::TempDir::new("noite-ci-run");
        let docker = run.path().join("docker");
        std::fs::write(
            &docker,
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/fake-docker.sh"
            )),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(run.path().join("step-exit"), "7").unwrap();
        std::fs::write(
            run.path().join("noite.ci.yaml"),
            "jobs:\n  build:\n    image: oven/bun:1.4.4\n    steps:\n      - name: build\n        run: bun run build\n",
        )
        .unwrap();
        let mut cfg = crate::config::config_for_tests();
        cfg.ci_docker_bin = docker.to_string_lossy().into_owned();
        let mut log = NullLog;
        let mut clock = BuildStageClock::default();
        run_builder_steps(
            &cfg,
            "ci-failed",
            run.path(),
            work.path(),
            &builder_sandbox(cache.path()),
            None,
            None,
            &mut log,
            &mut clock,
        )
        .await
        .expect_err("the failing step fails the CI stage");
        assert!(
            clock.elapsed_ms().is_some(),
            "an allowed step that ran and failed is measured"
        );

        // Image outside the allowlist: `run_with_events` refuses before it
        // emits any event, so no step ran and the stage is unknown.
        let rejected = crate::testutil::TempDir::new("noite-ci-rejected");
        std::fs::write(
            rejected.path().join("noite.ci.yaml"),
            "jobs:\n  build:\n    image: evil:1\n    steps:\n      - name: build\n        run: true\n",
        )
        .unwrap();
        let mut clock = BuildStageClock::default();
        let mut log = NullLog;
        run_builder_steps(
            &cfg,
            "ci-rejected",
            rejected.path(),
            work.path(),
            &builder_sandbox(cache.path()),
            None,
            None,
            &mut log,
            &mut clock,
        )
        .await
        .expect_err("a disallowed image is rejected");
        assert_eq!(
            clock.elapsed_ms(),
            None,
            "a pre-run image rejection is unknown, never 0"
        );
    }

    #[test]
    fn measured_stage_ms_rejects_only_unrepresentable_durations() {
        assert_eq!(measured_stage_ms(Duration::from_millis(0)), Some(0));
        assert_eq!(measured_stage_ms(Duration::from_millis(1234)), Some(1234));
        assert_eq!(
            measured_stage_ms(Duration::from_millis(MAX_BUILD_STAGE_MS as u64)),
            Some(MAX_BUILD_STAGE_MS)
        );
        assert_eq!(
            measured_stage_ms(Duration::from_millis(MAX_BUILD_STAGE_MS as u64 + 1)),
            None,
            "an implausible monotonic elapsed is unknown, not clamped"
        );
    }

    /// Instance accepted-config-keys allowlist (stack spec §4.6): a config
    /// using a key outside the allowlist fails the deploy with the key
    /// named, before staging. Runner-consumed keys (`release`, `build`)
    /// always pass — Noite strips them itself.
    #[tokio::test]
    async fn unknown_wrangler_key_fails_the_deploy_before_staging() {
        let tree = crate::testutil::TempDir::new("noite-allowlist-unknown");
        std::fs::write(
            tree.path().join("wrangler.json"),
            "{\"name\": \"a\", \"ai_gateway\": true}",
        )
        .unwrap();
        let allowed: Vec<String> = crate::config::DEFAULT_ACCEPTED_CONFIG_KEYS
            .iter()
            .map(|k| k.to_string())
            .collect();
        let err = super::strip_runner_keys_checked(tree.path(), &allowed)
            .await
            .expect_err("an unknown wrangler key must fail the deploy");
        assert!(
            err.to_string().contains("ai_gateway"),
            "the refusal names the key: {err:#}"
        );
    }
    /// A redirected or paged probe with pending migrations fails the deploy
    /// instead of logging "no migrations to run": the exact shape that used
    /// to activate new code over the old schema. A legacy 404 with tree
    /// files still falls through to the legacy endpoint, while a prebuilt
    /// upload bundle (no tree) with D1 refuses on any answered miss — its
    /// bundled migrations cannot be verified any other way. A git-built tree
    /// with D1 but no `db/migrations` keeps main's quiet skip: only
    /// upload-sourced projects refuse there. Anything at all passes when
    /// nothing is pending (empty tree, no D1).
    #[test]
    fn probe_miss_fails_closed_only_with_pending_migrations() {
        use crate::host::void_migrate::ProbeError;
        let redirected = ProbeError::Http {
            status: 308,
            preview: "https://new.example/x".to_string(),
        };
        let paged = ProbeError::Shape {
            preview: "<!doctype html>".to_string(),
        };
        let legacy_404 = ProbeError::Http {
            status: 404,
            preview: "not found".to_string(),
        };
        // Tree files pending: redirect and page answers fail closed.
        let reason =
            refuse_probe_miss(&redirected, false, false, false).expect("3xx with tree files fails");
        assert!(reason.contains("redirected"), "{reason}");
        let reason =
            refuse_probe_miss(&paged, false, false, false).expect("page with tree files fails");
        assert!(
            reason.contains("without the v2 migration shape"),
            "{reason}"
        );
        // Tree files + legacy 404: the legacy-endpoint path, not a refusal —
        // pre-v2 runtimes keep working.
        assert!(
            refuse_probe_miss(&legacy_404, false, false, false).is_none(),
            "legacy 404 with tree files keeps the legacy-endpoint path"
        );
        assert!(
            refuse_probe_miss(&legacy_404, false, true, false).is_none(),
            "legacy 404 with tree files keeps the legacy-endpoint path even with D1"
        );
        // Git-built tree with D1 but no `db/migrations`: the legacy path
        // logs the quiet skip, like on main — even on a 404.
        assert!(
            refuse_probe_miss(&legacy_404, true, true, false).is_none(),
            "git tree with D1 but no migrations keeps the legacy skip"
        );
        // Prebuilt upload bundle with D1 (no tree): any answered miss refuses.
        let reason =
            refuse_probe_miss(&legacy_404, true, true, true).expect("prebuilt-upload+D1 404 fails");
        assert!(reason.contains("no db/migrations tree"), "{reason}");
        assert!(
            refuse_probe_miss(&redirected, true, true, true).is_some()
                && refuse_probe_miss(&paged, true, true, true).is_some(),
            "prebuilt-upload+D1 redirect/page fail too"
        );
        // Nothing pending (empty tree, no D1): every miss passes through.
        assert!(
            refuse_probe_miss(&redirected, true, false, true).is_none()
                && refuse_probe_miss(&paged, true, false, true).is_none()
                && refuse_probe_miss(&legacy_404, true, false, true).is_none(),
            "no pending work, no failure"
        );
    }

    /// The CI lane sizes its flags from the container's own budget, never the
    /// cgroup globals: a capped leaf on a 32-thread box gets heap 459 and 1
    /// worker, and an uncapped install keeps the old 1024 MiB fallback —
    /// even where containment is unavailable and the globals stay unset.
    #[test]
    fn the_ci_lane_sizes_flags_from_its_own_container() {
        let (memory, cpus) = ci_container_budgets(613, 32);
        assert_eq!((memory, cpus), (613, 31));
        assert_eq!(
            crate::host::exec::node_heap_flag_for(memory, 0),
            Some("--max-old-space-size=459".to_string())
        );
        assert_eq!(
            crate::host::exec::pnpm_workers_flag_for(memory, cpus),
            Some("1".to_string())
        );
        // Uncapped builds keep the old 1024 MiB fallback.
        let (memory, cpus) = ci_container_budgets(0, 8);
        assert_eq!((memory, cpus), (1024, 7));
        assert_eq!(
            crate::host::exec::node_heap_flag_for(memory, 0),
            Some("--max-old-space-size=768".to_string())
        );
        assert_eq!(
            crate::host::exec::pnpm_workers_flag_for(memory, cpus),
            Some("2".to_string())
        );
    }

    /// Rollback is operator authority, not a preview build: it claims the
    /// production heavy lane whatever the target, so gate 2 holds — a
    /// rollback preempts queued previews under load instead of waiting
    /// behind them.
    #[test]
    fn rollback_claims_the_production_lane_on_any_target() {
        let preview = DeployTarget::Environment(Box::new(crate::models::Environment {
            id: "env-1".to_string(),
            app_id: "app-1".to_string(),
            label: "feat".to_string(),
            kind: crate::models::EnvironmentKind::Branch,
            git_ref: "refs/heads/feat".to_string(),
            created_by: String::new(),
            fleet_bucket: String::new(),
            listen_port: None,
            internal_port: None,
            status: crate::models::AppStatus::Pending,
            desired_state: crate::models::DesiredState::Running,
            asleep_since: None,
            woke_at: None,
            last_deploy_sha: None,
            last_deployed_at: None,
            seeded_at: None,
            public: false,
            last_error: None,
            deployed_config: None,
            auto_deploy: crate::models::AutoDeploy::default(),
            created_at: String::new(),
            updated_at: String::new(),
            app_slug: "shop".to_string(),
        }));
        assert_eq!(
            HeavyPriority::for_deploy(&DeployTarget::Production, DeployTrigger::Tip),
            HeavyPriority::Production
        );
        assert_eq!(
            HeavyPriority::for_deploy(&preview, DeployTrigger::Explicit),
            HeavyPriority::Preview
        );
        assert_eq!(
            HeavyPriority::for_deploy(&preview, DeployTrigger::Rollback),
            HeavyPriority::Production,
            "a rollback preempts previews even when it retires a preview target"
        );
    }

    /// One permit, held: a queued preview and a queued rollback race for
    /// it, and the rollback wins — the gate drains production first no
    /// matter who queued first. No sleeps: the loser stays pending until
    /// the winner's guard drops, which the test observes directly.
    #[tokio::test]
    async fn rollback_preempts_queued_preview_on_one_permit() {
        let gate = std::sync::Arc::new(HeavyGate::new(1));
        let held = gate.acquire(HeavyPriority::Background).await;
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let preview_gate = gate.clone();
        let preview_order = order.clone();
        let rollback_gate = gate.clone();
        let rollback_order = order.clone();
        let preview = tokio::spawn(async move {
            let _slot = preview_gate.acquire(HeavyPriority::Preview).await;
            preview_order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("preview");
        });
        // Yield once so the preview waiter enqueues before the rollback
        // waiter: winning from behind is the assertion, not FIFO luck.
        tokio::task::yield_now().await;
        let rollback = tokio::spawn(async move {
            let _slot = rollback_gate.acquire(HeavyPriority::Production).await;
            rollback_order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push("rollback");
        });
        // Both waiters must be enqueued before the permit frees: poll the
        // queue (no sleeps — a waiter that never enqueues trips the join
        // deadline below instead of wedging the test).
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while gate.queued() < 2 {
            if tokio::time::Instant::now() > deadline {
                panic!("waiters never queued");
            }
            tokio::task::yield_now().await;
        }
        drop(held);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            preview.await.expect("preview waiter");
            rollback.await.expect("rollback waiter");
        })
        .await;
        assert!(outcome.is_ok(), "both waiters drain");
        let seen = order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(seen, vec!["rollback", "preview"], "rollback drains first");
    }

    /// A convert-step heap abort keeps its header: the mapper strips only
    /// the invocation line (the whole converter script), and the V8 header
    /// sits on line two — so the final message still names both budgets
    /// instead of a raw V8 dump.
    #[test]
    fn convert_heap_abort_keeps_its_header() {
        let message = "node [\"--input-type=module\", \"-e\", \"...\"] exit None\nthe build step ran out of JavaScript heap (Node aborted with `FATAL ERROR: Reached heap limit`; the V8 ceiling is 459 MiB from a 613 MiB RAM budget, RUNNER_BUILD_MEMORY_MB, plus 600 MiB swap, RUNNER_BUILD_SWAP_MB). Raise the budget (if the box has the RAM for it) or deploy a prebuilt dist from CI; the runner and the apps kept serving\n<--- Last few GCs --->\nFATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory\n";
        let detail = convert_failure_detail(message);
        assert!(
            detail.contains("RUNNER_BUILD_MEMORY_MB"),
            "header survives, got {detail:?}"
        );
        assert!(
            detail.contains("RUNNER_BUILD_SWAP_MB"),
            "header survives, got {detail:?}"
        );
        assert!(
            !detail.contains("--input-type=module"),
            "argv stripped, got {detail:?}"
        );
    }

    /// A 30 KiB log ending in a V8 abort still persists the budget header:
    /// the summary reads the whole message, not the 24 KiB tail the detail
    /// keeps — so the row's `ERROR:` line names the budgets even when the
    /// header itself falls outside the tail.
    #[tokio::test]
    async fn fail_persists_the_heap_header_past_a_long_tail() {
        let pool = crate::db::connect("sqlite::memory:").await.unwrap();
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "failhead",
                slug: "failhead",
                user_id: "local",
                subdomain: "failhead.localhost",
                listen: 0,
                internal: 30103,
            },
        )
        .await
        .unwrap();
        let mut progress = Progress {
            pool: &pool,
            app_id: &app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "install",
        };
        let filler = "x".repeat(30 * 1024);
        let err = anyhow::anyhow!(
            "jup [\"install\"] exit None\nthe build step ran out of JavaScript heap (Node aborted with `FATAL ERROR: Reached heap limit`; the V8 ceiling is 459 MiB from a 613 MiB RAM budget, RUNNER_BUILD_MEMORY_MB, plus 600 MiB swap, RUNNER_BUILD_SWAP_MB). Raise the budget (if the box has the RAM for it) or deploy a prebuilt dist from CI; the runner and the apps kept serving\n{filler}\nFATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory\n"
        );
        progress.fail(&err).await.unwrap();
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(progress.id.clone().unwrap_or_default())
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            log.contains("RUNNER_BUILD_MEMORY_MB"),
            "header survives the tail cut"
        );
        assert!(
            log.contains("RUNNER_BUILD_SWAP_MB"),
            "header survives the tail cut"
        );
    }

    /// The CI cache volume is keyed by the app id, so a slug freed by a delete
    /// and taken by another app never mounts the departed tenant's package
    /// caches — and by this install's tag, so two installs sharing a container
    /// daemon never sweep away each other's caches.
    #[test]
    fn the_ci_cache_volume_is_keyed_by_app_id_and_install() {
        let cfg = crate::config::config_for_tests();
        let prefix = ci_cache_volume_prefix();
        let name = ci_cache_volume(&cfg, "6f1e-4a");
        assert!(name.starts_with(&ci_cache_volume_install_prefix(&cfg)));
        assert!(name.starts_with(prefix));
        assert!(name.ends_with("-6f1e-4a"));
        assert_ne!(
            ci_cache_volume(&cfg, "6f1e-4a"),
            ci_cache_volume(&cfg, "6f1e-4b")
        );
        let mut other = crate::config::config_for_tests();
        other.s3_bucket = format!("{}-other", cfg.s3_bucket);
        assert!(
            !name.starts_with(&ci_cache_volume_install_prefix(&other)),
            "another install's namespace is not ours"
        );
    }

    /// A real effective config read, the generation-checked activation
    /// writer, and the public verification read line up: the seal records
    /// exactly the config the deploy read, and the projection reports a
    /// positive association rather than trusting a singleton row alone.
    #[tokio::test]
    async fn activation_seal_matches_the_effective_config_read() {
        use crate::host::target_fence::{self, FenceEnter};

        let dir =
            std::env::temp_dir().join(format!("noite-activation-seal-{}", crate::models::new_id()));
        let deploy_root = dir.join("deploy");
        std::fs::create_dir_all(&deploy_root).expect("deploy root");
        std::fs::write(
            deploy_root.join("wrangler.json"),
            r#"{
                "name": "sealed",
                "d1_databases": [{"binding": "DB", "database_name": "sealed-db"}],
                "triggers": {"crons": ["0 0 * * *"]}
            }"#,
        )
        .expect("write config");
        let config = super::effective_config(&deploy_root)
            .await
            .expect("real effective config");
        let fingerprint = crate::config_fingerprint::activated_config_fingerprint(Some(&config));

        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "sealed",
                slug: "sealed",
                user_id: "local",
                subdomain: "sealed.localhost",
                listen: 30210,
                internal: 30211,
            },
        )
        .await
        .expect("seed app");
        // The deploy's own post-activate writer records the config it read;
        // the seal below must bind that same value to the attempt.
        crate::db::set_deployed_config(&pool, &app.id, Some(&config))
            .await
            .expect("record effective config");
        let target = DeployTarget::Production;
        let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let entered = target_fence::enter(&pool, &app, &target, sha, DeployTrigger::Tip)
            .await
            .expect("enter");
        let FenceEnter::Proceed(fence) = entered else {
            panic!("a fresh sha must proceed");
        };
        for next in [
            crate::deployment_target::TargetDeployStatus::Building,
            crate::deployment_target::TargetDeployStatus::Checking,
            crate::deployment_target::TargetDeployStatus::Staging,
            crate::deployment_target::TargetDeployStatus::Migrating,
            crate::deployment_target::TargetDeployStatus::Activating,
        ] {
            let outcome = crate::deployment_target::transition(
                &pool,
                &fence.target_id,
                &fence.deployment_id,
                fence.generation,
                next,
                None,
            )
            .await
            .expect("step");
            assert!(matches!(
                outcome,
                crate::deployment_target::TransitionOutcome::Applied
            ));
        }
        assert!(
            target_fence::activate_for_route(&pool, &fence, Some(&fingerprint))
                .await
                .expect("activation"),
            "the winning generation activates"
        );
        let deployment = crate::deployment_target::get_deployment(&pool, &fence.deployment_id)
            .await
            .expect("read deployment")
            .expect("deployment row");
        assert_eq!(
            deployment.activated_config_fingerprint.as_deref(),
            Some(fingerprint.as_str()),
            "the seal is the exact config the deploy read"
        );
        crate::db::mark_deploy_live(&pool, &app.id, None, sha)
            .await
            .expect("record serving sha");

        let verification =
            crate::service::transfer_verification::project_verification(&pool, None, &app.id)
                .await
                .expect("verification read")
                .expect("project");
        assert_eq!(verification.manifest_association, "verified");
        assert_eq!(verification.status, "ok");
        assert_eq!(
            verification
                .manifest
                .as_ref()
                .expect("manifest")
                .bindings
                .crons,
            vec!["0 0 * * *"]
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A client that waits for the serving pointer sends its first request
    /// the moment the target flips. The fenced publish routes exactly the
    /// committed serving state: the winning generation lands on the edge,
    /// and a stale generation publishes nothing instead of clobbering the
    /// newer route.
    #[tokio::test]
    async fn fenced_publish_routes_only_the_winning_generation() {
        use crate::deployment_target::TargetDeployStatus;
        use crate::host::target_fence::{self, FenceEnter};

        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let dir =
            std::env::temp_dir().join(format!("noite-route-fenced-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut cfg = crate::config::config_for_tests();
        cfg.routes_path = dir.join("routes.json").to_string_lossy().into_owned();
        // Nothing listens here: the live push fails fast; the file is the table.
        cfg.caddy_admin_url = "http://127.0.0.1:9".into();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "blog",
                slug: "blog",
                user_id: "local",
                subdomain: "blog.localhost",
                listen: 30100,
                internal: 30101,
            },
        )
        .await
        .expect("seed app");
        let target = DeployTarget::Production;
        let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let entered = target_fence::enter(&pool, &app, &target, sha, DeployTrigger::Tip)
            .await
            .expect("enter");
        let FenceEnter::Proceed(fence) = entered else {
            panic!("a fresh sha must proceed");
        };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
        ] {
            let outcome = crate::deployment_target::transition(
                &pool,
                &fence.target_id,
                &fence.deployment_id,
                fence.generation,
                next,
                None,
            )
            .await
            .expect("step");
            assert!(
                matches!(
                    outcome,
                    crate::deployment_target::TransitionOutcome::Applied
                ),
                "{next:?} must apply"
            );
        }
        assert!(
            target_fence::activate_for_route(&pool, &fence, None)
                .await
                .expect("activate"),
            "the winning generation activates"
        );
        super::publish_guarded_route(&pool, &cfg, &app, &target, sha, &fence)
            .await
            .expect("publish");

        let raw = std::fs::read_to_string(&cfg.routes_path).expect("route table written");
        let table: crate::host::edge_table::EdgeTable =
            serde_json::from_str(&raw).expect("route table");
        let host = format!("blog.{}", cfg.tenant_bases()[0]).to_lowercase();
        assert!(
            table.exact.contains_key(&host),
            "{host} not routed: {:?}",
            table.exact.keys().collect::<Vec<_>>()
        );
        let served = crate::deployment_target::get_target(&pool, &fence.target_id)
            .await
            .expect("read target")
            .expect("target exists");
        assert_eq!(served.serving_sha.as_deref(), Some(sha));
        // A back-to-back activation wins the target: the older fence must
        // refuse instead of publishing its stale route underneath.
        let sha2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let entered = target_fence::enter(&pool, &app, &target, sha2, DeployTrigger::Tip)
            .await
            .expect("second enter");
        assert!(
            matches!(entered, FenceEnter::Proceed(_)),
            "a newer sha proceeds at a new generation"
        );
        let stale = super::publish_guarded_route(&pool, &cfg, &app, &target, sha, &fence)
            .await
            .expect_err("a stale generation must not publish");
        assert!(
            format!("{stale:#}").contains("superseded"),
            "stale publish names the winner: {stale:#}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// Should-fix 2: a successful publish clears any hold the target still
    /// carries. A restore whose reactivate failed re-holds the route in
    /// memory and keeps the persisted row; the next deploy serves fine but
    /// must not leave the target at 503. Holding the target right up to the
    /// publish proves both halves: the table carries the route (the memory
    /// hold released before the push built it) and the row is gone.
    #[tokio::test]
    async fn publish_clears_a_leftover_divert_hold() {
        use crate::deployment_target::TargetDeployStatus;
        use crate::host::edge_table::HeldTarget;
        use crate::host::target_fence::{self, FenceEnter};

        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let dir =
            std::env::temp_dir().join(format!("noite-route-hold-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut cfg = crate::config::config_for_tests();
        cfg.routes_path = dir.join("routes.json").to_string_lossy().into_owned();
        cfg.caddy_admin_url = "http://127.0.0.1:9".into();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "holdclear",
                slug: "holdclear",
                user_id: "local",
                subdomain: "holdclear.localhost",
                listen: 30200,
                internal: 30201,
            },
        )
        .await
        .expect("seed app");
        let target = DeployTarget::Production;
        let sha = "cccccccccccccccccccccccccccccccccccccccc";
        let entered = target_fence::enter(&pool, &app, &target, sha, DeployTrigger::Tip)
            .await
            .expect("enter");
        let FenceEnter::Proceed(fence) = entered else {
            panic!("a fresh sha must proceed");
        };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
        ] {
            crate::deployment_target::transition(
                &pool,
                &fence.target_id,
                &fence.deployment_id,
                fence.generation,
                next,
                None,
            )
            .await
            .expect("step");
        }
        assert!(
            target_fence::activate_for_route(&pool, &fence, None)
                .await
                .expect("activate"),
            "the generation activates"
        );
        // A leftover hold from a failed restore: memory + persisted row.
        crate::host::edge_table::hold_target(HeldTarget::App(app.id.clone()));
        crate::deployment_target::record_divert_hold(
            &pool,
            &format!("app:{}", app.id),
            &app.id,
            None,
            r#"[["w","abc"]]"#,
            "w",
        )
        .await
        .expect("record hold");
        super::publish_guarded_route(&pool, &cfg, &app, &target, sha, &fence)
            .await
            .expect("publish");
        let raw = std::fs::read_to_string(&cfg.routes_path).expect("route table written");
        let table: crate::host::edge_table::EdgeTable =
            serde_json::from_str(&raw).expect("route table");
        let host = format!("holdclear.{}", cfg.tenant_bases()[0]).to_lowercase();
        assert!(
            table.exact.contains_key(&host),
            "{host} not routed: {:?}",
            table.exact.keys().collect::<Vec<_>>()
        );
        assert!(
            crate::deployment_target::list_divert_holds(&pool)
                .await
                .expect("list")
                .is_empty(),
            "a successful publish clears the persisted hold row"
        );
        // The memory hold released too: re-holding then releasing leaves no
        // trace, and a second publish still routes (no 503).
        crate::host::edge_table::release_target(&HeldTarget::App(app.id.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Caddy admin stand-in: answers `GET /edge/routes` with generation 0
    /// (so a push is due) and every `POST` with `status` and `body`. It keeps
    /// accepting connections because `push_routes` probes the live generation
    /// on an unchanged table before deciding to push.
    async fn admin_stub(status: &'static str, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let addr = listener.local_addr().expect("stub addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    // Headers, then exactly Content-Length body bytes:
                    // answering early would reset the connection and read as
                    // "unreachable".
                    loop {
                        let Ok(n) = sock.read(&mut chunk).await else {
                            return;
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf);
                        if let Some(end) = text.find("\r\n\r\n") {
                            let len = text[..end]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if buf.len() >= end + 4 + len {
                                break;
                            }
                        }
                        if n == 0 {
                            return;
                        }
                    }
                    let is_get = buf.starts_with(b"GET ");
                    let (status, body) = if is_get {
                        ("200 OK", "{\"generation\":0,\"routes\":0}")
                    } else {
                        (status, body)
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    /// A deploy whose route the edge refuses must not go on to report
    /// success: the running edge keeps its previous table, without the
    /// target, so a client that trusted the serving pointer would get
    /// "Starting". An edge that accepts the table lets it through. The
    /// serving pointer still flips first (the fenced activation owns it);
    /// the refusal fails the publish step, not the activation.
    #[tokio::test]
    async fn a_deploy_the_edge_refuses_to_route_fails() {
        use crate::deployment_target::TargetDeployStatus;
        use crate::host::target_fence::{self, FenceEnter};

        async fn activated_fence(
            pool: &sqlx::SqlitePool,
            app: &crate::models::App,
            target: &DeployTarget,
            sha: &str,
        ) -> target_fence::TargetFence {
            let entered = target_fence::enter(pool, app, target, sha, DeployTrigger::Tip)
                .await
                .expect("enter");
            let FenceEnter::Proceed(fence) = entered else {
                panic!("a fresh sha must proceed");
            };
            for next in [
                TargetDeployStatus::Building,
                TargetDeployStatus::Checking,
                TargetDeployStatus::Staging,
                TargetDeployStatus::Migrating,
                TargetDeployStatus::Activating,
            ] {
                let outcome = crate::deployment_target::transition(
                    pool,
                    &fence.target_id,
                    &fence.deployment_id,
                    fence.generation,
                    next,
                    None,
                )
                .await
                .expect("step");
                assert!(
                    matches!(
                        outcome,
                        crate::deployment_target::TransitionOutcome::Applied
                    ),
                    "{next:?} must apply"
                );
            }
            assert!(
                target_fence::activate_for_route(pool, &fence, None)
                    .await
                    .expect("activate"),
                "the winning generation activates"
            );
            fence
        }

        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let dir =
            std::env::temp_dir().join(format!("noite-route-refused-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut cfg = crate::config::config_for_tests();
        cfg.routes_path = dir.join("routes.json").to_string_lossy().into_owned();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "blog",
                slug: "blog",
                user_id: "local",
                subdomain: "blog.localhost",
                listen: 30100,
                internal: 30101,
            },
        )
        .await
        .expect("seed app");
        let target = DeployTarget::Production;
        let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let fence = activated_fence(&pool, &app, &target, sha).await;

        cfg.caddy_admin_url = admin_stub("409 Conflict", "stale generation").await;
        let refused = super::publish_guarded_route(&pool, &cfg, &app, &target, sha, &fence)
            .await
            .expect_err("a refused table must fail the deploy");
        assert!(
            format!("{refused:#}").contains("stale generation"),
            "{refused:#}"
        );

        cfg.caddy_admin_url = admin_stub("200 OK", "{}").await;
        super::publish_guarded_route(&pool, &cfg, &app, &target, sha, &fence)
            .await
            .expect("an accepted table lets the deploy through");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn deploy_root_must_stay_in_the_worktree() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("noite-deploy-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (src, outside) = (base.join("src"), base.join("outside"));
        std::fs::create_dir_all(src.join("dist")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("wrangler.json"), "{}").unwrap();
        let src = src.canonicalize().unwrap();

        assert_eq!(
            contained_deploy_root(&src, &src.join("dist")).unwrap(),
            src.join("dist")
        );
        symlink(&outside, src.join("evil")).unwrap();
        assert!(contained_deploy_root(&src, &src.join("evil")).is_err());
        symlink(
            outside.join("wrangler.json"),
            src.join("dist/wrangler.json"),
        )
        .unwrap();
        assert!(contained_deploy_root(&src, &src.join("dist")).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn runner_keys_are_stripped_and_other_keys_survive() {
        let jsonc = "{\n  // tenant comment\n  \"name\": \"a\",\n  \"release\": \"bun run migrate\",\n  \"build\": { \"command\": \"make\" },\n  \"main\": \"index.js\"\n}";
        let (out, dropped, _) = translate_wrangler_config(jsonc)
            .unwrap()
            .expect("rewritten");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v.get("release").is_none());
        assert!(v.get("build").is_none());
        assert_eq!(v["name"], "a");
        assert_eq!(v["main"], "index.js");
        assert!(
            dropped.is_empty(),
            "runner keys are not reported: {dropped:?}"
        );
        // No keys to strip, but the missing default rules still rewrite it.
        let (out, _, _) = translate_wrangler_config("{\"name\": \"a\"}")
            .unwrap()
            .expect("rewritten for the missing rules");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["rules"].is_array());
    }

    #[test]
    fn cloudflare_only_keys_are_translated_away_before_cello_deploy() {
        // Ember's shape: deployment-target metadata plus bindings Noite does
        // not provide. Cello refuses those, so the runner translates them
        // away and the deploy succeeds with `env.IMAGES` missing; `send_email`
        // is now honoured as Cello's native binding through the cohosted
        // proxy.
        let jsonc = "{\n  \"name\": \"ember\",\n  \"main\": \"apps/worker/src/index.ts\",\n  \"compatibility_flags\": [\"nodejs_compat\"],\n  \"observability\": { \"enabled\": true },\n  \"upload_source_maps\": true,\n  \"workers_dev\": true,\n  \"preview_urls\": false,\n  \"previews\": {},\n  \"images\": { \"binding\": \"IMAGES\" },\n  \"send_email\": [{ \"name\": \"EMAIL\" }],\n  \"vars\": { \"STORAGE_BACKEND\": \"do-sqlite\" },\n  \"d1_databases\": [{ \"binding\": \"DB\" }]\n}";
        let (out, mut dropped, _) = translate_wrangler_config(jsonc)
            .unwrap()
            .expect("rewritten");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        dropped.sort();
        assert_eq!(
            dropped,
            [
                "images",
                "observability",
                "preview_urls",
                "previews",
                "upload_source_maps",
                "workers_dev",
            ]
        );
        for key in dropped.iter() {
            assert!(v.get(key).is_none(), "{key} survives");
        }
        assert_eq!(
            v["send_email"],
            json!([{"name": "EMAIL", "service": "noite-void-proxy"}])
        );
        assert_eq!(v["name"], "ember");
        assert_eq!(v["main"], "apps/worker/src/index.ts");
        assert_eq!(v["vars"]["STORAGE_BACKEND"], "do-sqlite");
        assert_eq!(v["d1_databases"][0]["binding"], "DB");
    }

    #[test]
    fn native_bindings_map_to_cello_and_placement_is_validated() {
        let config = "{\n  \"name\": \"native\",\n  \"main\": \"worker.js\",\n  \"ai\": {\"binding\": \"AI\"},\n  \"send_email\": [{\"name\": \"EMAIL\", \"allowed_sender_addresses\": [\"a@example.com\"]}, {\"name\": \"EMAIL2\", \"destination_address\": \"b@example.com\"}],\n  \"placement\": {\"mode\": \"smart\", \"hint\": \"wnam\"},\n  \"limits\": {\"cpu_ms\": 100, \"subrequests\": 10},\n  \"version_metadata\": {\"binding\": \"VERSION\"}\n}";
        let (out, dropped, _) = translate_wrangler_config(config)
            .unwrap()
            .expect("rewritten");
        assert!(dropped.is_empty(), "{dropped:?}");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["ai"],
            json!({"binding": "AI", "service": "noite-void-proxy"})
        );
        assert_eq!(
            v["send_email"],
            json!([
                {"name": "EMAIL", "service": "noite-void-proxy", "allowed_sender_addresses": ["a@example.com"]},
                {"name": "EMAIL2", "service": "noite-void-proxy", "destination_address": "b@example.com"}
            ])
        );
        assert!(v.get("placement").is_none(), "single-host no-op");
        assert_eq!(v["limits"], json!({"cpu_ms": 100, "subrequests": 10}));
        assert_eq!(v["version_metadata"], json!({"binding": "VERSION"}));
        // A different delivery/AI service is platform-owned, and a malformed
        // placement is refused with Void's exact shape message.
        for bad in [
            "{\"name\":\"x\",\"send_email\":[{\"name\":\"EMAIL\",\"service\":\"other\"}]}",
            "{\"name\":\"x\",\"send_email\":[{\"name\":\"__VOID_PROXY\"}]}",
            "{\"name\":\"x\",\"send_email\":[{\"name\":\"ASSETS\"}]}",
            "{\"name\":\"x\",\"send_email\":[{\"name\":\"USAGE_EVENTS_QUEUE\"}]}",
            "{\"name\":\"x\",\"send_email\":[{\"name\":\" EMAIL \"}]}",
            "{\"name\":\"x\",\"ai\":{\"binding\":\"AI\",\"service\":\"other\"}}",
            "{\"name\":\"x\",\"ai\":{\"binding\":\"__VOID_PROXY\"}}",
            "{\"name\":\"x\",\"ai\":{\"binding\":\"ASSETS\"}}",
            "{\"name\":\"x\",\"ai\":{\"binding\":\" AI \"}}",
            "{\"name\":\"x\",\"placement\":{\"mode\":\"maybe\"}}",
            "{\"name\":\"x\",\"placement\":{\"mode\":\"off\",\"extra\":1}}",
        ] {
            assert!(translate_wrangler_config(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn native_proxy_apps_keep_their_config_and_get_no_identity_vars() {
        let tree = crate::testutil::TempDir::new("noite-native-proxy");
        let path = tree.path().join("wrangler.json");
        let original = r#"{
  "name": "native",
  "main": "worker.js",
  "ai": {"binding": "AI", "service": "noite-void-proxy"},
  "send_email": [{"name": "EMAIL", "service": "noite-void-proxy"}],
  "kv_namespaces": [{"binding": "ISR_CACHE", "id": "my-own-cache"}]
}"#;
        std::fs::write(&path, original).unwrap();
        let pool = crate::db::connect("sqlite::memory:").await.unwrap();
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "native",
                slug: "native",
                user_id: "local",
                subdomain: "native.localhost",
                listen: 31010,
                internal: 31011,
            },
        )
        .await
        .unwrap();
        let (token, log) = super::prepare_proxy_runtime(
            &pool,
            &app,
            None,
            None,
            tree.path(),
            &[],
            None,
            "Settings",
            false,
            false,
            true,
        )
        .await
        .unwrap();
        assert!(token.is_some(), "proxy script still gets its token");
        assert!(log.unwrap().contains("__VOID_PROXY_TOKEN"));
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, original, "native config must not gain runner vars");
        assert!(!after.contains("__VOID_PROXY_TOKEN"));
        assert!(!after.contains("__VOID_ACCESS_IDENTITY"));
        assert!(!after.contains("__PROJECT_ID"));
        assert!(
            !after.contains("\"__VOID_PROXY\""),
            "no __VOID_PROXY service added"
        );
        assert!(after.contains("\"binding\": \"ISR_CACHE\", \"id\": \"my-own-cache\""));
    }

    #[test]
    fn version_metadata_fills_from_the_deployment_identity() {
        let tree = crate::testutil::TempDir::new("noite-version-meta");
        std::fs::write(
            tree.path().join("wrangler.json"),
            r#"{"name":"v","main":"w.js","version_metadata":{"binding":"VERSION","tag":"v1"}}"#,
        )
        .unwrap();
        assert!(
            super::fill_version_metadata(tree.path(), "dep-42", "2026-12-17T12:00:00.000Z")
                .unwrap()
        );
        let value: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(tree.path().join("wrangler.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            value["version_metadata"],
            json!({
                "binding": "VERSION",
                "id": "dep-42",
                "tag": "v1",
                "timestamp": "2026-12-17T12:00:00.000Z",
            })
        );
        // Configs without the binding are left alone.
        let plain = crate::testutil::TempDir::new("noite-version-plain");
        std::fs::write(plain.path().join("wrangler.json"), r#"{"name":"v"}"#).unwrap();
        assert!(
            !super::fill_version_metadata(plain.path(), "dep-42", "2026-12-17T12:00:00.000Z")
                .unwrap()
        );
    }

    #[test]
    fn wrangler_default_module_rules_are_added_when_absent() {
        // Wrangler bundles Text (.txt, .html, .sql), Data (.bin) and
        // CompiledWasm (.wasm) without a `rules` key; Cello only honors
        // declared rules, so the runner injects the same defaults instead of
        // failing the build on the first text import.
        let (out, _, rules_added) =
            translate_wrangler_config("{\"name\": \"a\", \"main\": \"w.ts\"}")
                .unwrap()
                .expect("rewritten for the missing rules");
        assert!(rules_added, "the log line needs the flag");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let rules = v["rules"].as_array().expect("rules injected");
        let text = rules
            .iter()
            .find(|r| r["type"] == "Text")
            .expect("a Text rule");
        for glob in ["**/*.txt", "**/*.html", "**/*.sql"] {
            assert!(
                text["globs"]
                    .as_array()
                    .is_some_and(|g| g.contains(&json!(glob))),
                "{glob} covered"
            );
        }
        // A config that names its own rules is left alone: the author took
        // control of loaders, so there is nothing to translate.
        let untouched =
            "{\"name\": \"a\", \"rules\": [{\"type\": \"Text\", \"globs\": [\"**/*.md\"]}]}";
        assert!(translate_wrangler_config(untouched).unwrap().is_none());
    }

    /// A source config that is a symlink is refused, not rewritten through:
    /// the default-rule injection makes nearly every config need a rewrite,
    /// and the write runs as the runner.
    #[tokio::test]
    async fn a_symlinked_source_config_is_refused_not_rewritten() {
        let tree = crate::testutil::TempDir::new("noite-strip-symlink");
        let outside = crate::testutil::TempDir::new("noite-strip-outside");
        let target = outside.path().join("victim.json");
        let original = "{\"name\": \"victim\"}";
        std::fs::write(&target, original).unwrap();
        std::os::unix::fs::symlink(&target, tree.path().join("wrangler.json")).unwrap();
        let err = super::strip_runner_keys(tree.path())
            .await
            .expect_err("a symlinked config is refused");
        assert!(err.to_string().contains("symlink"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), original);
    }

    /// Cello refuses the whole deploy on one rule glob it cannot read as an
    /// extension match (`rule_extension` in Cello's `deploy.rs`: `**/*.`
    /// then a name with none of `* ? . / \ [ {`). The injected defaults land
    /// in every rule-less config, so one bad glob fails every such deploy.
    #[test]
    fn injected_module_rule_globs_are_cello_extension_matches() {
        let rules = super::wrangler_default_module_rules();
        let globs: Vec<&str> = rules
            .as_array()
            .expect("rules")
            .iter()
            .flat_map(|rule| rule["globs"].as_array().expect("globs"))
            .map(|glob| glob.as_str().expect("glob string"))
            .collect();
        assert!(!globs.is_empty());
        for glob in globs {
            let ext = glob.strip_prefix("**/*.").unwrap_or_else(|| {
                panic!("{glob:?} is not of the form **/*.ext");
            });
            assert!(
                !ext.is_empty() && !ext.contains(['*', '?', '.', '/', '\\', '[', '{']),
                "cello refuses {glob:?}"
            );
        }
    }

    /// Cello refuses `rules` next to `no_bundle`, so a no-bundle config gets
    /// none injected (and is not rewritten for them).
    #[test]
    fn no_bundle_configs_get_no_injected_rules() {
        let config = "{\"name\": \"a\", \"main\": \"w.js\", \"no_bundle\": true}";
        assert!(translate_wrangler_config(config).unwrap().is_none());
        let with_cf_key =
            "{\"name\": \"a\", \"main\": \"w.js\", \"no_bundle\": true, \"workers_dev\": true}";
        let (out, dropped, rules_added) = translate_wrangler_config(with_cf_key)
            .unwrap()
            .expect("rewritten for the Cloudflare-only key");
        assert_eq!(dropped, vec!["workers_dev".to_string()]);
        assert!(!rules_added);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v.get("rules").is_none(), "{out}");
    }

    #[test]
    fn build_script_is_read_from_scripts_only() {
        assert!(has_build_script(
            &json!({ "scripts": { "build": "vite build" } })
        ));
        assert!(!has_build_script(&json!({ "scripts": { "build": " " } })));
        // A dependency named "build" used to count as a build script.
        assert!(!has_build_script(
            &json!({ "dependencies": { "build": "1.0.0" } })
        ));
        assert!(!has_build_script(&json!({ "name": "x" })));
    }

    #[test]
    fn wrangler_build_command_and_cwd() {
        let b = parse_wrangler_build(
            &json!({ "build": { "command": " npm run build ", "cwd": "web" } }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(b.command, "npm run build");
        assert_eq!(b.cwd, std::path::PathBuf::from("web"));
        assert!(parse_wrangler_build(&json!({ "build": { "command": "" } }))
            .unwrap()
            .is_none());
        assert!(parse_wrangler_build(&json!({ "name": "x" }))
            .unwrap()
            .is_none());
        assert!(
            parse_wrangler_build(&json!({ "build": { "command": "x", "cwd": "../up" } })).is_err()
        );
        assert!(
            parse_wrangler_build(&json!({ "build": { "command": "x", "cwd": "/etc" } })).is_err()
        );
    }

    #[test]
    fn failure_summary_finds_the_error_line() {
        // Vite: a heading, then the message on the next line.
        let vite = "bun [\"run\", \"build\"] exit Some(1)\nvite v7.3.6 building...\nerror during build:\n[vite]: Rollup failed to resolve import \"x\" from \"src/index.ts\".\nerror: script \"build\" exited with code 1";
        assert_eq!(
            failure_summary("build", vite),
            "build failed: [vite]: Rollup failed to resolve import \"x\" from \"src/index.ts\"."
        );
        // No error line: the error's own first line.
        assert_eq!(
            failure_summary("deploy", "cello deploy timed out\nsomething"),
            "deploy failed: cello deploy timed out"
        );
    }

    #[test]
    fn container_platform_follows_the_nodes_arch() {
        assert_eq!(go_arch("x86_64"), "amd64");
        assert_eq!(go_arch("aarch64"), "arm64");
        assert_eq!(go_arch("riscv64"), "riscv64");
    }

    /// The detached end-of-deploy step: the build worktree is gone afterwards.
    #[tokio::test]
    async fn wipe_worktree_drops_the_build_worktree() {
        let base =
            std::env::temp_dir().join(format!("noite-wipe-worktree-{}", crate::models::new_id()));
        let work = base.join("build");
        std::fs::create_dir_all(work.join("src/node_modules/dep")).unwrap();
        std::fs::write(work.join("src/node_modules/dep/index.d.ts"), "export {};\n").unwrap();

        wipe_worktree(work.clone()).await;

        assert!(!work.exists(), "the worktree is wiped");
        let _ = std::fs::remove_dir_all(&base);
    }

    // --- migrate step -------------------------------------------------------

    /// One `migrate` step against a fake worker with no v2 handler (every
    /// probe 404s, so the step takes the legacy path) and an empty pushed
    /// tree: returns the step's outcome and the deploy log. `upload` marks
    /// the app upload-sourced (a `void_project` row, like `void deploy`
    /// leaves), so the prebuilt-upload+D1 refusal applies; git-built trees
    /// keep main's quiet skip.
    async fn run_migrate_once(
        tag: &str,
        wrangler_json: &str,
        upload: bool,
    ) -> (Result<(), String>, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            axum::serve(listener, axum::Router::new()).await.unwrap();
        });
        let pool = crate::db::connect("sqlite::memory:").await.unwrap();
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "migtest",
                slug: "migtest",
                user_id: "local",
                subdomain: "migtest.localhost",
                listen: i64::from(port),
                internal: 30101,
            },
        )
        .await
        .unwrap();
        if upload {
            sqlx::query("INSERT INTO void_project (app_id, created_at) VALUES (?, ?)")
                .bind(&app.id)
                .bind("2026-01-01T00:00:00Z")
                .execute(&pool)
                .await
                .unwrap();
        }
        let base =
            std::env::temp_dir().join(format!("noite-migrate-{}-{}", tag, crate::models::new_id()));
        let src = base.join("src");
        let root = base.join("root");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("wrangler.json"), wrangler_json).unwrap();
        let target = DeployTarget::Production;
        let mut progress = Progress {
            pool: &pool,
            app_id: &app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "migrate",
        };
        let outcome = migrate_void_app(MigrateInputs {
            pool: &pool,
            cfg: &cfg,
            app: &app,
            target: &target,
            src_dir: &src,
            deploy_root: &root,
            commit_sha: "abc123",
            progress: &mut progress,
        })
        .await
        .map_err(|e| e.to_string());
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(progress.id.clone().unwrap_or_default())
            .fetch_one(&pool)
            .await
            .unwrap_or_default();
        handle.abort();
        let _ = std::fs::remove_dir_all(&base);
        (outcome, log)
    }

    /// A prebuilt pg tree (no `db/migrations`, older runtime with no v2
    /// handler) is refused loudly: the hyperdrive check runs before the
    /// empty-tree early return, so the deploy can never go green with an
    /// empty database.
    #[tokio::test]
    async fn legacy_pg_app_with_no_tree_files_is_still_refused() {
        let (outcome, _) = run_migrate_once(
            "pg",
            r#"{"hyperdrive": [{"binding": "HYPERDRIVE"}]}"#,
            false,
        )
        .await;
        let err = outcome.unwrap_err();
        assert!(
            err.contains("refusing to deploy with an empty database"),
            "{}",
            err
        );
    }

    /// The same empty tree without hyperdrive still skips quietly (main
    /// #138, faa159d): a git-built tree with D1 but no `db/migrations`
    /// takes the legacy path, which logs "no migrations to run".
    #[tokio::test]
    async fn legacy_empty_sqlite_tree_skips_migrations() {
        let (outcome, log) =
            run_migrate_once("sqlite", r#"{"d1_databases": [{"binding": "DB"}]}"#, false).await;
        outcome.expect("an empty sqlite tree skips the step");
        assert!(log.contains("migrate: no migrations to run"), "{}", log);
    }

    /// The same empty tree on an upload-sourced project is refused: with no
    /// db/migrations files the bundled migrations cannot be verified any
    /// other way, so a legacy 404 fails the deploy instead of logging
    /// "no migrations to run".
    #[tokio::test]
    async fn legacy_empty_sqlite_upload_tree_with_d1_is_refused() {
        let (outcome, _) = run_migrate_once(
            "sqlite-upload",
            r#"{"d1_databases": [{"binding": "DB"}]}"#,
            true,
        )
        .await;
        let err = outcome.unwrap_err();
        assert!(err.contains("pushes no db/migrations tree"), "{err}");
    }

    // --- tenant D1 migrations -------------------------------------------------

    /// One tenant `migrate` step against the fake Cello: a deploy root with
    /// the config and migration files, canned `execute` rows before/after,
    /// and an optional `apply.fail`. Returns the step outcome, the deploy
    /// log, and the fake's argv log.
    async fn run_tenant_migrate_once(
        tag: &str,
        wrangler_json: &str,
        files: &[(&str, &str)],
        before: &str,
        after: &str,
        apply_fail: Option<&str>,
    ) -> (Result<(), String>, String, String) {
        let pool = crate::db::connect("sqlite::memory:").await.unwrap();
        let mut cfg = crate::config::config_for_tests();
        let dir = crate::testutil::TempDir::new(&format!("noite-tenant-d1-{tag}"));
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake-cello-tenant-d1.sh");
        std::os::unix::fs::symlink(&fixture, dir.path().join("cello")).unwrap();
        cfg.cello_bin = dir.path().join("cello").to_string_lossy().into_owned();
        std::fs::write(dir.path().join("execute-before"), before).unwrap();
        std::fs::write(dir.path().join("execute-after"), after).unwrap();
        if let Some(message) = apply_fail {
            std::fs::write(dir.path().join("apply.fail"), message).unwrap();
        }
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "tenant-d1",
                slug: "tenant-d1",
                user_id: "local",
                subdomain: "tenant-d1.localhost",
                listen: 30300,
                internal: 30301,
            },
        )
        .await
        .unwrap();
        let base = std::env::temp_dir().join(format!(
            "noite-tenant-mig-{tag}-{}",
            crate::models::new_id()
        ));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("wrangler.json"), wrangler_json).unwrap();
        for (rel, contents) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, contents).unwrap();
        }
        let log_path = dir.path().join("argv.log");
        let _ = std::fs::write(&log_path, "");
        let log_env = log_path.to_string_lossy().into_owned();
        let dir_env = dir.path().to_string_lossy().into_owned();
        let cello_bin = cfg.cello_bin.clone();
        let env: Vec<(&str, &str)> = vec![
            ("FAKE_CELLO_LOG", log_env.as_str()),
            ("FAKE_CELLO_DIR", dir_env.as_str()),
        ];
        let cello = crate::host::void_cohost::CelloDeploy {
            cello_bin: cello_bin.as_str(),
            env: &env,
            bucket: "s3://noite/fleets/tenant-d1",
            endpoint: "http://rustfs:9000",
            region: "us-east-1",
            timeout: std::time::Duration::from_secs(30),
            sourcemap: None,
        };
        let mut progress = Progress {
            pool: &pool,
            app_id: &app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "deploy",
        };
        let scope_key = crate::host::credentials::Scope::app(&app).key();
        let outcome = super::migrate_tenant_d1(&cfg, &cello, &scope_key, &root, &mut progress)
            .await
            .map_err(|e| e.to_string());
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(progress.id.clone().unwrap_or_default())
            .fetch_one(&pool)
            .await
            .unwrap_or_default();
        let argv = std::fs::read_to_string(&log_path).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&base);
        (outcome, log, argv)
    }

    /// A deploy with a `migrations_dir` applies it through Cello and names
    /// the migration in the log. Before this step existed the same deploy
    /// left the table missing (Cello recorded the declaration but nothing
    /// applied it).
    #[tokio::test]
    async fn tenant_d1_apply_runs_per_binding_and_names_each() {
        let (outcome, log, argv) = run_tenant_migrate_once(
            "apply",
            r#"{"name": "a", "d1_databases": [{"binding": "DB", "database_name": "demo"}]}"#,
            &[("migrations/0001_init.sql", "CREATE TABLE t (id INTEGER);")],
            "",
            "{\"name\":\"0001_init.sql\"}\n",
            None,
        )
        .await;
        outcome.expect("apply succeeds");
        assert!(
            argv.contains("migrations") && argv.contains("apply") && argv.contains("demo"),
            "{}",
            argv
        );
        assert!(
            log.contains("migrate: D1 `demo`: applied \"0001_init.sql\""),
            "{}",
            log
        );
    }

    /// A failing migration fails the deploy (the caller runs this before
    /// activate on a redeploy, so the previous generation keeps serving).
    #[tokio::test]
    async fn tenant_d1_failing_migration_fails_the_deploy() {
        let (outcome, _, _) = run_tenant_migrate_once(
            "fail",
            r#"{"name": "a", "d1_databases": [{"binding": "DB", "database_name": "demo"}]}"#,
            &[("migrations/0001_init.sql", "BAD SQL")],
            "",
            "",
            Some("near \"BAD\": syntax error"),
        )
        .await;
        let err = outcome.unwrap_err();
        assert!(
            err.contains("demo") && err.contains("migrations failed"),
            "{}",
            err
        );
    }

    /// A binding with no migration files skips quietly.
    #[tokio::test]
    async fn tenant_d1_no_files_skips_quietly() {
        let (outcome, log, argv) = run_tenant_migrate_once(
            "empty",
            r#"{"name": "a", "d1_databases": [{"binding": "DB", "database_name": "demo"}]}"#,
            &[],
            "",
            "",
            None,
        )
        .await;
        outcome.expect("empty dir skips");
        assert!(!argv.contains("apply"), "{}", argv);
        assert!(log.contains("migrate: no migrations to run"), "{}", log);
    }

    /// One cohosted script render for the staged-migrate seam: the proxy
    /// stages beside the app, so the invoke pins prove the cohosted
    /// scripts ride staged together with the app as `--target`.
    static STAGED_PROXY: crate::host::void_cohost::CohostedScript =
        crate::host::void_cohost::CohostedScript {
            name: "test-proxy",
            main: "worker.js",
            sources: &[],
            order: 0,
        };

    fn staged_proxy() -> crate::host::void_cohost::RenderedCohost {
        crate::host::void_cohost::RenderedCohost {
            script: &STAGED_PROXY,
            secret_vars: &[],
            config: json!({
                "name": "test-proxy",
                "main": "worker.js",
                "compatibility_date": "2026-09-01",
            }),
            extra_sources: Vec::new(),
            extra_hash_input: Vec::new(),
            declares_containers: false,
            read_root: None,
        }
    }

    /// The staged-migrate seam: a memory pool, a test app, a pushed tree
    /// with one migration, a deploy root, and the fake Cello answering
    /// `deploy` plus fixture-driven `invoke`. Every guard cleans up on
    /// drop, including on a failing assert.
    struct StagedSeam {
        pool: sqlx::SqlitePool,
        cfg: crate::config::Config,
        app: crate::models::App,
        dir: crate::testutil::TempDir,
        src: crate::testutil::TempDir,
        root: crate::testutil::TempDir,
        bin: String,
        list_hash: String,
    }

    impl StagedSeam {
        async fn spawn(tag: &str) -> Self {
            let pool = crate::db::connect("sqlite::memory:").await.unwrap();
            let dir = crate::testutil::TempDir::new(&format!("noite-staged-{tag}"));
            // A symlink to the committed script, never a fresh file: the
            // cohost seam's rule (ETXTBSY under parallel load).
            let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/fake-cello-cohost.sh");
            std::os::unix::fs::symlink(&fixture, dir.path().join("cello")).unwrap();
            let mut cfg = crate::config::config_for_tests();
            let bin = dir.path().join("cello").to_string_lossy().into_owned();
            cfg.cello_bin = bin.clone();
            let app = crate::db::create_app(
                &pool,
                &cfg,
                crate::db::NewApp {
                    name: "staged-mig",
                    slug: "staged-mig",
                    user_id: "local",
                    subdomain: "staged-mig.localhost",
                    listen: 30200,
                    internal: 30201,
                },
            )
            .await
            .unwrap();
            let src = crate::testutil::TempDir::new(&format!("noite-staged-src-{tag}"));
            std::fs::create_dir_all(src.path().join("db/migrations")).unwrap();
            std::fs::write(
                src.path().join("db/migrations/0001.sql"),
                "CREATE TABLE users (\n  id INTEGER PRIMARY KEY,\n  email TEXT NOT NULL\n);\n",
            )
            .unwrap();
            let root = crate::testutil::TempDir::new(&format!("noite-staged-root-{tag}"));
            std::fs::write(
                root.path().join("wrangler.json"),
                r#"{"name": "test-app", "main": "worker.js"}"#,
            )
            .unwrap();
            let files = crate::host::void_migrate::collect_migrations(
                &crate::host::void_migrate::resolve_migrations_dir(src.path()).unwrap(),
            )
            .unwrap();
            let bundle = crate::host::void_migrate::build_plan_bundle(&files).unwrap();
            Self {
                pool,
                cfg,
                app,
                dir,
                src,
                root,
                bin,
                list_hash: bundle.migration_list_hash,
            }
        }

        /// The `cello` invocation shape the stage and the staged migrate
        /// share: the fake's log and dir ride the env, like the operator
        /// token and bucket credentials ride `CELLO_*` in production.
        fn cello<'x>(
            &'x self,
            env: &'x [(&'x str, &'x str)],
        ) -> crate::host::void_cohost::CelloDeploy<'x> {
            crate::host::void_cohost::CelloDeploy {
                cello_bin: &self.bin,
                env,
                bucket: "s3://noite/fleets/staged-mig",
                endpoint: "http://rustfs:9000",
                region: "us-east-1",
                timeout: std::time::Duration::from_secs(30),
                sourcemap: None,
            }
        }

        /// Write one `--json` invoke fixture: the full result envelope the
        /// fake cats to stdout for the endpoint `name`.
        fn write_invoke(&self, name: &str, status: u16, body: &str) {
            use base64::Engine as _;
            let envelope = serde_json::json!({
                "status": status,
                "headers": {},
                "body": base64::engine::general_purpose::STANDARD.encode(body),
            });
            std::fs::write(
                self.dir.path().join(name),
                serde_json::to_string(&envelope).unwrap(),
            )
            .unwrap();
        }

        fn fail_invoke(&self, name: &str, message: &str) {
            std::fs::write(self.dir.path().join(format!("{name}.fail")), message).unwrap();
        }

        fn write_capabilities(&self) {
            let body = serde_json::json!({
                "protocolVersion": 2,
                "dialect": "sqlite",
                "classifierVersion": crate::host::void_migrate::CLASSIFIER_VERSION,
                "migrationListHash": self.list_hash,
                "destructiveValidation": "passed",
                "endpoints": {"auth": "/auth"},
            });
            self.write_invoke("invoke-capabilities", 200, &body.to_string());
        }

        fn invocations(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("invocations.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        /// The fake's env, owned: the log and dir paths the fake reads, like
        /// the operator token and bucket credentials ride `CELLO_*`.
        fn fake_env(&self) -> (String, String) {
            (
                self.dir
                    .path()
                    .join("invocations.log")
                    .to_string_lossy()
                    .into_owned(),
                self.dir.path().to_string_lossy().into_owned(),
            )
        }
    }

    /// The `activate` invocations among the fake's log lines.
    fn staged_activates(calls: &[String]) -> Vec<&String> {
        calls
            .iter()
            .filter(|call| call.starts_with("activate "))
            .collect()
    }

    /// The staged-migrate sequencing: a failing migrate runs no activate,
    /// so the old version keeps serving. The fake stages proxy + app, the
    /// capabilities probe negotiates v2, the app endpoint answers `ok:
    /// false` — definitive — and the activate never runs.
    #[tokio::test]
    async fn staged_migrate_failure_runs_no_activate() {
        let seam = StagedSeam::spawn("fail").await;
        seam.write_capabilities();
        seam.write_invoke(
            "invoke-app",
            200,
            r#"{"ok":false,"migrations":[],"error":"boom"}"#,
        );
        let log = seam
            .dir
            .path()
            .join("invocations.log")
            .to_string_lossy()
            .into_owned();
        let dir = seam.dir.path().to_string_lossy().into_owned();
        let env = vec![
            ("FAKE_CELLO_LOG", log.as_str()),
            ("FAKE_CELLO_DIR", dir.as_str()),
        ];
        let cello = seam.cello(&env);
        let target = DeployTarget::Production;
        let app_side = crate::host::void_cohost::FleetApp {
            dir: seam.root.path(),
            cwd: None,
            timeout: std::time::Duration::from_secs(30),
            sourcemap: None,
            read_root: None,
        };
        let staged = crate::host::void_cohost::stage_fleet_in_order(
            &seam.pool,
            &seam.app.id,
            None,
            &cello,
            &[staged_proxy()],
            &app_side,
        )
        .await
        .expect("stage");
        assert_eq!(
            staged.generation,
            vec![
                ("test-proxy".to_string(), "0000000000000001".to_string()),
                ("test-app".to_string(), "0000000000000002".to_string()),
            ]
        );
        let mut progress = Progress {
            pool: &seam.pool,
            app_id: &seam.app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "migrate",
        };
        let err = migrate_void_app_staged(
            MigrateInputs {
                pool: &seam.pool,
                cfg: &seam.cfg,
                app: &seam.app,
                target: &target,
                src_dir: seam.src.path(),
                deploy_root: seam.root.path(),
                commit_sha: "abc123",
                progress: &mut progress,
            },
            &cello,
            &staged,
        )
        .await
        .expect_err("a failed migrate fails the deploy");
        assert!(
            format!("{err:#}").contains("migration failed: boom"),
            "{err:#}"
        );
        let calls = seam.invocations();
        let app_invoke = calls
            .iter()
            .find(|call| call.contains("--path /__void/migrate/app "))
            .expect("the app endpoint runs through invoke");
        // The invoke pinned the staged generation together, app as target.
        for pinned in [
            "test-proxy=0000000000000001",
            "test-app=0000000000000002",
            "--target test-app",
            "--header-env x-void-internal=NOITE_VOID_PROXY_TOKEN",
            "--json",
            "--bucket s3://noite/fleets/staged-mig",
        ] {
            assert!(app_invoke.contains(pinned), "{app_invoke}");
        }
        assert!(
            staged_activates(&calls).is_empty(),
            "no activate after a failed migrate: {calls:?}"
        );
        // Nothing committed: no cohost hash names staged content.
        let stored = crate::db::get_cohost_hash(&seam.pool, &seam.app.id, None, "test-proxy")
            .await
            .unwrap();
        assert_eq!(stored, None);
    }

    /// A successful staged migrate activates the staged generation: the
    /// same pins the invoke saw, with the app as primary — and the auth
    /// migrations run before activation too.
    #[tokio::test]
    async fn staged_migrate_success_activates_the_staged_generation() {
        let seam = StagedSeam::spawn("ok").await;
        seam.write_capabilities();
        seam.write_invoke(
            "invoke-app",
            200,
            r#"{"ok":true,"migrations":[{"name":"0001.sql","applied":true}]}"#,
        );
        seam.write_invoke("invoke-auth", 200, r#"{"ok":true}"#);
        let log = seam
            .dir
            .path()
            .join("invocations.log")
            .to_string_lossy()
            .into_owned();
        let dir = seam.dir.path().to_string_lossy().into_owned();
        let env = vec![
            ("FAKE_CELLO_LOG", log.as_str()),
            ("FAKE_CELLO_DIR", dir.as_str()),
        ];
        let cello = seam.cello(&env);
        let target = DeployTarget::Production;
        let app_side = crate::host::void_cohost::FleetApp {
            dir: seam.root.path(),
            cwd: None,
            timeout: std::time::Duration::from_secs(30),
            sourcemap: None,
            read_root: None,
        };
        let staged = crate::host::void_cohost::stage_fleet_in_order(
            &seam.pool,
            &seam.app.id,
            None,
            &cello,
            &[staged_proxy()],
            &app_side,
        )
        .await
        .expect("stage");
        let mut progress = Progress {
            pool: &seam.pool,
            app_id: &seam.app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "migrate",
        };
        migrate_void_app_staged(
            MigrateInputs {
                pool: &seam.pool,
                cfg: &seam.cfg,
                app: &seam.app,
                target: &target,
                src_dir: seam.src.path(),
                deploy_root: seam.root.path(),
                commit_sha: "abc123",
                progress: &mut progress,
            },
            &cello,
            &staged,
        )
        .await
        .expect("staged migrate");
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(progress.id.clone().unwrap_or_default())
            .fetch_one(&seam.pool)
            .await
            .unwrap();
        assert!(log.contains("migrate: applied 1"), "{log}");
        assert!(log.contains("migrate: auth migrations applied"), "{log}");
        let stats = crate::host::void_cohost::activate_staged(
            &seam.pool,
            &seam.app.id,
            None,
            &cello,
            staged,
        )
        .await
        .expect("activate");
        assert_eq!(stats.activate_attempts, 1);
        let calls = seam.invocations();
        let activates = staged_activates(&calls);
        assert_eq!(activates.len(), 1, "{calls:?}");
        for pinned in [
            "test-proxy=0000000000000001",
            "test-app=0000000000000002",
            "--primary test-app",
        ] {
            assert!(activates[0].contains(pinned), "{}", activates[0]);
        }
        let stored = crate::db::get_cohost_hash(&seam.pool, &seam.app.id, None, "test-proxy")
            .await
            .unwrap();
        assert!(stored.is_some());
    }

    /// An activate failure after a successful staged migrate is reported
    /// under `deploy`, not the finished `migrate` step: the activate runs
    /// through the helper that resumes the deploy step first.
    #[tokio::test]
    async fn staged_migrate_success_then_failed_activate_reports_deploy() {
        let seam = StagedSeam::spawn("activate-fail").await;
        seam.write_capabilities();
        seam.write_invoke(
            "invoke-app",
            200,
            r#"{"ok":true,"migrations":[{"name":"0001.sql","applied":true}]}"#,
        );
        seam.write_invoke("invoke-auth", 200, r#"{"ok":true}"#);
        let log = seam
            .dir
            .path()
            .join("invocations.log")
            .to_string_lossy()
            .into_owned();
        let dir = seam.dir.path().to_string_lossy().into_owned();
        let env = vec![
            ("FAKE_CELLO_LOG", log.as_str()),
            ("FAKE_CELLO_DIR", dir.as_str()),
        ];
        let cello = seam.cello(&env);
        let target = DeployTarget::Production;
        let app_side = crate::host::void_cohost::FleetApp {
            dir: seam.root.path(),
            cwd: None,
            timeout: std::time::Duration::from_secs(30),
            sourcemap: None,
            read_root: None,
        };
        let staged = crate::host::void_cohost::stage_fleet_in_order(
            &seam.pool,
            &seam.app.id,
            None,
            &cello,
            &[staged_proxy()],
            &app_side,
        )
        .await
        .expect("stage");
        let mut progress = Progress {
            pool: &seam.pool,
            app_id: &seam.app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "deploy",
        };
        migrate_void_app_staged(
            MigrateInputs {
                pool: &seam.pool,
                cfg: &seam.cfg,
                app: &seam.app,
                target: &target,
                src_dir: seam.src.path(),
                deploy_root: seam.root.path(),
                commit_sha: "abc123",
                progress: &mut progress,
            },
            &cello,
            &staged,
        )
        .await
        .expect("staged migrate");
        assert_eq!(progress.step, "migrate");
        // Fail the activate: the next Cello call, plus one more for the
        // infra retry a loud failure earns.
        let n = seam.invocations().len();
        for i in [n, n + 1] {
            std::fs::write(
                seam.dir.path().join(format!("fail-{i}")),
                "activate blew up",
            )
            .unwrap();
        }
        let err = activate_after_staged_migrate(
            &seam.pool,
            &seam.app,
            &target,
            &cello,
            staged,
            &mut progress,
        )
        .await
        .expect_err("a failed activate fails the deploy");
        progress.fail(&err).await.unwrap();
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(progress.id.clone().unwrap_or_default())
            .fetch_one(&seam.pool)
            .await
            .unwrap();
        assert!(log.contains("ERROR: deploy failed"), "{log}");
        assert!(!log.contains("migrate failed"), "{log}");
    }

    /// An unknown staged outcome reconciles: no envelope from the app
    /// endpoint reconciles through the attempt endpoint, like the fleet
    /// path, and the deploy proceeds to the activate.
    #[tokio::test]
    async fn staged_migrate_unknown_outcome_reconciles() {
        let seam = StagedSeam::spawn("unknown").await;
        seam.write_capabilities();
        seam.fail_invoke("invoke-app", "invoke blew up");
        seam.write_invoke(
            "invoke-attempt",
            200,
            r#"{"ok":true,"migrations":[{"name":"0001.sql","applied":true}]}"#,
        );
        seam.write_invoke("invoke-auth", 200, r#"{"ok":true}"#);
        let log = seam
            .dir
            .path()
            .join("invocations.log")
            .to_string_lossy()
            .into_owned();
        let dir = seam.dir.path().to_string_lossy().into_owned();
        let env = vec![
            ("FAKE_CELLO_LOG", log.as_str()),
            ("FAKE_CELLO_DIR", dir.as_str()),
        ];
        let cello = seam.cello(&env);
        let target = DeployTarget::Production;
        let app_side = crate::host::void_cohost::FleetApp {
            dir: seam.root.path(),
            cwd: None,
            timeout: std::time::Duration::from_secs(30),
            sourcemap: None,
            read_root: None,
        };
        let staged = crate::host::void_cohost::stage_fleet_in_order(
            &seam.pool,
            &seam.app.id,
            None,
            &cello,
            &[],
            &app_side,
        )
        .await
        .expect("stage");
        let mut progress = Progress {
            pool: &seam.pool,
            app_id: &seam.app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "migrate",
        };
        migrate_void_app_staged(
            MigrateInputs {
                pool: &seam.pool,
                cfg: &seam.cfg,
                app: &seam.app,
                target: &target,
                src_dir: seam.src.path(),
                deploy_root: seam.root.path(),
                commit_sha: "abc123",
                progress: &mut progress,
            },
            &cello,
            &staged,
        )
        .await
        .expect("reconciled migrate succeeds");
        let calls = seam.invocations();
        let reconciles: Vec<_> = calls
            .iter()
            .filter(|call| call.contains("--path /__void/migrate/app/attempt/"))
            .collect();
        assert_eq!(reconciles.len(), 1, "{calls:?}");
    }

    /// Stage proxy + app through the fake and run the pre-activation canary,
    /// like `deploy_inner` does between stage and activate: the `cello`
    /// shape rides `env` (owned by the caller), the proxy token rides the
    /// staged client when the seam has one — `None` for a plain worker.
    /// Returns the staged generation and the probe outcome.
    async fn stage_and_probe<'a>(
        seam: &'a StagedSeam,
        env: &[(&str, &str)],
        token: Option<&str>,
        progress: &mut Progress<'a>,
    ) -> (crate::host::void_cohost::StagedFleet, anyhow::Result<()>) {
        let cello = seam.cello(env);
        let app_side = crate::host::void_cohost::FleetApp {
            dir: seam.root.path(),
            cwd: None,
            timeout: std::time::Duration::from_secs(30),
            sourcemap: None,
            read_root: None,
        };
        let staged = crate::host::void_cohost::stage_fleet_in_order(
            &seam.pool,
            &seam.app.id,
            None,
            &cello,
            &[staged_proxy()],
            &app_side,
        )
        .await
        .expect("stage");
        let outcome = probe_staged_generation(&seam.cfg, &cello, &staged, token, progress).await;
        (staged, outcome)
    }

    fn probe_progress<'a>(seam: &'a StagedSeam) -> Progress<'a> {
        Progress {
            pool: &seam.pool,
            app_id: &seam.app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "deploy",
        }
    }

    /// The full pre-activation sequence: the staged generation answers the
    /// canary, so the deploy activates the staged pins with the app as
    /// primary. The probe rides `cello invoke` with the staged pins,
    /// `--target` the app, `HEAD` and the configured path; the proxy token
    /// travels in the environment, never argv.
    #[tokio::test]
    async fn staged_probe_200_then_activate_serves_the_staged_generation() {
        let seam = StagedSeam::spawn("probe-ok").await;
        seam.write_invoke("invoke-probe", 200, "");
        let (log, dir) = seam.fake_env();
        let env = vec![
            ("FAKE_CELLO_LOG", log.as_str()),
            ("FAKE_CELLO_DIR", dir.as_str()),
        ];
        let mut progress = probe_progress(&seam);
        let (staged, outcome) =
            stage_and_probe(&seam, &env, Some("proxy-secret"), &mut progress).await;
        outcome.expect("a 200 probe passes");
        let calls = seam.invocations();
        let probe = calls
            .iter()
            .find(|call| call.contains("--method HEAD"))
            .expect("the probe runs through invoke");
        for pinned in [
            "test-proxy=0000000000000001",
            "test-app=0000000000000002",
            "--target test-app",
            "--path / ",
            "--header-env x-void-internal=NOITE_VOID_PROXY_TOKEN",
            "--json",
            "--bucket s3://noite/fleets/staged-mig",
        ] {
            assert!(probe.contains(pinned), "{probe}");
        }
        assert!(
            !probe.contains("proxy-secret"),
            "no secret on argv: {probe}"
        );
        let token_log =
            std::fs::read_to_string(seam.dir.path().join("invoke-token.log")).unwrap_or_default();
        assert!(
            token_log.lines().any(|line| line == "proxy-secret"),
            "the proxy token rides the environment: {token_log:?}"
        );
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(progress.id.clone().unwrap_or_default())
            .fetch_one(&seam.pool)
            .await
            .unwrap();
        assert!(
            log.contains("probe: staged generation answered HEAD / with 200"),
            "{log}"
        );
        let cello = seam.cello(&env);
        let stats = crate::host::void_cohost::activate_staged(
            &seam.pool,
            &seam.app.id,
            None,
            &cello,
            staged,
        )
        .await
        .expect("activate");
        assert_eq!(stats.activate_attempts, 1);
        let calls = seam.invocations();
        let activates = staged_activates(&calls);
        assert_eq!(activates.len(), 1, "{calls:?}");
        for pinned in [
            "test-proxy=0000000000000001",
            "test-app=0000000000000002",
            "--primary test-app",
        ] {
            assert!(activates[0].contains(pinned), "{}", activates[0]);
        }
    }

    /// A 500 probe fails the deploy with nothing activated, so the previous
    /// generation keeps serving. A plain worker has no proxy token, so none
    /// rides along — the probe still runs.
    #[tokio::test]
    async fn staged_probe_500_runs_no_activate() {
        let seam = StagedSeam::spawn("probe-500").await;
        seam.write_invoke("invoke-probe", 500, "broken");
        let (log, dir) = seam.fake_env();
        let env = vec![
            ("FAKE_CELLO_LOG", log.as_str()),
            ("FAKE_CELLO_DIR", dir.as_str()),
        ];
        let mut progress = probe_progress(&seam);
        let (_staged, outcome) = stage_and_probe(&seam, &env, None, &mut progress).await;
        let err = outcome.expect_err("a 500 probe fails the deploy");
        let detail = format!("{err:#}");
        assert!(detail.contains("failed its probe (HTTP 500)"), "{detail}");
        assert!(
            detail.contains("previous version still serving"),
            "{detail}"
        );
        let calls = seam.invocations();
        assert!(
            calls.iter().any(|call| call.contains("--method HEAD")),
            "the probe ran: {calls:?}"
        );
        assert!(
            staged_activates(&calls).is_empty(),
            "no activate after a failed probe: {calls:?}"
        );
    }

    /// A probe the staged generation never answers fails closed: no
    /// activate, so the previous generation keeps serving.
    #[tokio::test]
    async fn staged_probe_transport_failure_runs_no_activate() {
        let seam = StagedSeam::spawn("probe-transport").await;
        seam.fail_invoke("invoke-probe", "invoke blew up");
        let (log, dir) = seam.fake_env();
        let env = vec![
            ("FAKE_CELLO_LOG", log.as_str()),
            ("FAKE_CELLO_DIR", dir.as_str()),
        ];
        let mut progress = probe_progress(&seam);
        let (_staged, outcome) = stage_and_probe(&seam, &env, None, &mut progress).await;
        let err = outcome.expect_err("a missing probe answer fails the deploy");
        let detail = format!("{err:#}");
        assert!(detail.contains("transport failure"), "{detail}");
        assert!(
            detail.contains("previous version still serving"),
            "{detail}"
        );
        let calls = seam.invocations();
        assert!(
            staged_activates(&calls).is_empty(),
            "no activate after a failed probe: {calls:?}"
        );
    }

    /// A first deploy (no node lease yet) cannot run `cello invoke`: the
    /// probe skips and the deploy activates, because no old version is
    /// serving to protect.
    #[tokio::test]
    async fn staged_probe_without_a_live_fleet_activates() {
        let seam = StagedSeam::spawn("probe-no-fleet").await;
        seam.fail_invoke(
            "invoke-probe",
            "no node leases in the bucket; cello invoke needs a running fleet",
        );
        let (log, dir) = seam.fake_env();
        let env = vec![
            ("FAKE_CELLO_LOG", log.as_str()),
            ("FAKE_CELLO_DIR", dir.as_str()),
        ];
        let mut progress = probe_progress(&seam);
        let (staged, outcome) = stage_and_probe(&seam, &env, None, &mut progress).await;
        outcome.expect("no live fleet skips the probe");
        let cello = seam.cello(&env);
        let stats = crate::host::void_cohost::activate_staged(
            &seam.pool,
            &seam.app.id,
            None,
            &cello,
            staged,
        )
        .await
        .expect("activate");
        assert_eq!(stats.activate_attempts, 1);
        let calls = seam.invocations();
        assert!(
            staged_activates(&calls).len() == 1,
            "no-fleet probe still activates: {calls:?}"
        );
    }

    /// An empty probe path disables the canary: no invoke runs, and the
    /// deploy activates unprobed, as before.
    #[tokio::test]
    async fn staged_probe_disabled_runs_no_probe_call() {
        let mut seam = StagedSeam::spawn("probe-disabled").await;
        seam.cfg.deploy_probe_path = String::new();
        let (log, dir) = seam.fake_env();
        let env = vec![
            ("FAKE_CELLO_LOG", log.as_str()),
            ("FAKE_CELLO_DIR", dir.as_str()),
        ];
        let mut progress = probe_progress(&seam);
        let (staged, outcome) = stage_and_probe(&seam, &env, None, &mut progress).await;
        outcome.expect("a disabled probe passes");
        let calls = seam.invocations();
        assert!(
            !calls.iter().any(|call| call.contains("--method HEAD")),
            "no probe call when disabled: {calls:?}"
        );
        let cello = seam.cello(&env);
        let stats = crate::host::void_cohost::activate_staged(
            &seam.pool,
            &seam.app.id,
            None,
            &cello,
            staged,
        )
        .await
        .expect("activate");
        assert_eq!(stats.activate_attempts, 1);
    }

    /// Worker warnings land as one write: the first twenty lines plus a
    /// count covering the rest and the entries the array cap dropped — never
    /// one sqlite write per warning.
    #[tokio::test]
    async fn migrate_warnings_log_first_twenty_plus_a_count() {
        let pool = crate::db::connect("sqlite::memory:").await.unwrap();
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "migwarn",
                slug: "migwarn",
                user_id: "local",
                subdomain: "migwarn.localhost",
                listen: 30100,
                internal: 30101,
            },
        )
        .await
        .unwrap();
        let mut progress = Progress {
            pool: &pool,
            app_id: &app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "migrate",
        };
        let response = crate::host::void_migrate::MigrateResponse {
            ok: true,
            attempt_id: None,
            migrations: Vec::new(),
            confirmed_applied: Vec::new(),
            confirmed_skipped: Vec::new(),
            stability: None,
            warnings: (0..25).map(|i| format!("warning {}", i)).collect(),
            error: None,
            warnings_dropped: 100,
            migrations_dropped: 0,
        };
        log_migrate_warnings(&mut progress, &response)
            .await
            .expect("log warnings");
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(progress.id.clone().unwrap_or_default())
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(log.contains("migrate: warning: warning 0\n"), "{}", log);
        assert!(log.contains("migrate: warning: warning 19\n"), "{}", log);
        assert!(!log.contains("warning 20"), "{}", log);
        assert!(
            log.contains("migrate: ...and 105 more warnings\n"),
            "{}",
            log
        );
    }

    /// Outcome name lists show the first twenty with a count, and stay one
    /// line: quoting flattens U+2028 instead of passing it through.
    #[test]
    fn quoted_caps_names_and_flattens_separators() {
        let names: Vec<String> = (0..25).map(|i| format!("{:04}.sql", i)).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let out = quoted(&refs);
        assert!(out.contains("\"0019.sql\""), "{}", out);
        assert!(!out.contains("0020.sql"), "{}", out);
        assert!(out.contains("...and 5 more"), "{}", out);
        let sneaky = quoted(&["a\u{2028}b.sql"]);
        assert!(!sneaky.contains('\u{2028}'), "{:?}", sneaky);
        assert_eq!(sneaky.lines().count(), 1);
    }

    /// A run the operator stopped records `cancelled`, not `failed`: the row
    /// says who ended it, its own error names the stop, and the target's chip
    /// is `failed` (nothing is building for it, the previous release keeps
    /// serving).
    #[tokio::test]
    async fn a_stopped_run_closes_its_row_as_cancelled() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "stopped",
                slug: "stopped",
                user_id: "local",
                subdomain: "stopped.localhost",
                listen: 30110,
                internal: 30111,
            },
        )
        .await
        .expect("seed app");
        let row = crate::db::upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Building,
            Some("abc123"),
            "▸ build: bun run build\n",
        )
        .await
        .expect("deploy row");
        let token = crate::host::cancel::CANCELS.register(&row.id);
        assert_eq!(
            crate::host::cancel::CANCELS.cancel(&row.id),
            crate::host::cancel::CancelOutcome::Signalled
        );

        let mut progress = Progress {
            cancel: Some(token),
            environment_id: None,
            id: Some(row.id.clone()),
            pool: &pool,
            app_id: &app.id,
            sha: Some("abc123".into()),
            step: "build",
        };
        progress
            .fail(&anyhow::anyhow!(crate::host::cancel::CANCELLED))
            .await
            .expect("record the stop");

        let closed = crate::db::get_deploy(&pool, &app.id, &row.id)
            .await
            .expect("read deploy")
            .expect("deploy row");
        assert_eq!(closed.status, DeployStatus::Cancelled);
        assert_eq!(
            closed.error.as_deref(),
            Some(crate::host::cancel::CANCELLED)
        );
        assert!(
            closed.updated_at >= closed.created_at,
            "the cancel is the row's last write"
        );
        assert!(
            closed.log.contains("ERROR: cancelled by the operator"),
            "{}",
            closed.log
        );
        let stopped = crate::db::get_app(&pool, &app.id)
            .await
            .expect("read app")
            .expect("app row");
        assert_eq!(stopped.status, crate::models::AppStatus::Failed);
        assert_eq!(
            stopped.last_error, None,
            "the stop is the deploy row's error, not the app's last error"
        );
        crate::host::cancel::CANCELS.release(&row.id);
    }

    // --- live staging / migration safety (§3.2, gate 2) --------------------------

    /// The pending detectors see the files the migrate steps would apply: a
    /// Void `db/migrations` tree and a tenant `migrations_dir` each flip the
    /// gate, while a missing or empty dir leaves it clear. The first-deploy
    /// and parked fail-closed paths below key on exactly this.
    #[tokio::test]
    async fn pending_detectors_find_the_files_the_migrate_steps_would_apply() {
        let src = crate::testutil::TempDir::new("noite-pending-void");
        assert!(
            !has_pending_void_migrations(src.path()).await.unwrap(),
            "a tree without db/migrations has nothing pending"
        );
        std::fs::create_dir_all(src.path().join("db/migrations")).unwrap();
        std::fs::write(
            src.path().join("db/migrations/seed.sql"),
            "INSERT INTO t VALUES (1);",
        )
        .unwrap();
        assert!(
            !has_pending_void_migrations(src.path()).await.unwrap(),
            "seed.sql is not a migration (Void collect rule)"
        );
        std::fs::write(
            src.path().join("db/migrations/0001.sql"),
            "CREATE TABLE users (id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        assert!(has_pending_void_migrations(src.path()).await.unwrap());

        let root = crate::testutil::TempDir::new("noite-pending-tenant");
        std::fs::write(
            root.path().join("wrangler.json"),
            r#"{"d1_databases": [{"binding": "DB", "database_name": "demo"}]}"#,
        )
        .unwrap();
        assert!(
            !has_pending_tenant_migrations(root.path()).await.unwrap(),
            "a binding without a migrations dir has nothing pending"
        );
        std::fs::create_dir_all(root.path().join("migrations")).unwrap();
        assert!(
            !has_pending_tenant_migrations(root.path()).await.unwrap(),
            "an empty migrations dir has nothing pending"
        );
        std::fs::write(
            root.path().join("migrations/0001_init.sql"),
            "CREATE TABLE t (id INTEGER);",
        )
        .unwrap();
        assert!(has_pending_tenant_migrations(root.path()).await.unwrap());
    }

    /// The unreachable-staged gate fails closed with pending files and falls
    /// back with an empty tree: a first deploy or a parked fleet that cannot
    /// boot never activates the new code on the old schema, while a
    /// migration-free tree still activates and migrates after, as before.
    #[tokio::test]
    async fn unreachable_staged_migrate_with_pending_files_refuses_activate() {
        let pool = crate::db::connect("sqlite::memory:").await.unwrap();
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "staged-gate",
                slug: "staged-gate",
                user_id: "local",
                subdomain: "staged-gate.localhost",
                listen: 30400,
                internal: 30401,
            },
        )
        .await
        .unwrap();
        let mut progress = Progress {
            pool: &pool,
            app_id: &app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "deploy",
        };
        let err = refuse_staged_unavailable(
            &mut progress,
            true,
            &anyhow::anyhow!("no node leases in the bucket"),
        )
        .await
        .expect_err("pending files refuse the activate");
        assert!(
            format!("{err:#}").contains("refusing to activate with pending migrations"),
            "{err:#}"
        );
        refuse_staged_unavailable(
            &mut progress,
            false,
            &anyhow::anyhow!("no node leases in the bucket"),
        )
        .await
        .expect("an empty tree falls back to post-activation");
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(progress.id.clone().unwrap_or_default())
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(log.contains("migrating after activation"), "{log}");
    }

    /// Snapshot keys land under the deploy's snapshot dir with the database
    /// name flattened into a file: tenant-controlled `/` and `..` cannot
    /// escape the dir, and an empty name still names a file.
    #[test]
    fn snapshot_keys_are_scoped_and_safe() {
        assert_eq!(
            snapshot_object_key("blog", "dep1", "demo"),
            "fleets/blog/snapshots/pre-dep1/demo.sql"
        );
        assert_eq!(
            snapshot_object_key("blog", "dep1", "../../evil"),
            "fleets/blog/snapshots/pre-dep1/.._.._evil.sql"
        );
        assert_eq!(sanitize_snapshot_name(""), "_");
        assert_eq!(sanitize_snapshot_name("demo-2.0_x"), "demo-2.0_x");
    }

    /// Retention keeps the newest snapshots and prunes the rest: seven
    /// `pre-<id>` dirs under the bound of five prune exactly the two oldest
    /// by mtime, while foreign keys and unparseable listings prune nothing.
    #[test]
    fn snapshot_retention_prunes_oldest_beyond_keep() {
        let mut contents = Vec::new();
        for day in 1..=7 {
            contents.push(serde_json::json!({
                "Key": format!("fleets/blog/snapshots/pre-d{day}/demo.sql"),
                "LastModified": format!("2026-12-{day:02}T00:00:00.000Z"),
                "Size": 10,
                "ETag": "\"x\"",
            }));
        }
        contents.push(serde_json::json!({
            "Key": "fleets/blog/snapshots/manual/demo.sql",
            "LastModified": "2020-01-01T00:00:00.000Z",
            "Size": 10,
            "ETag": "\"x\"",
        }));
        let listing = serde_json::json!({ "Contents": contents }).to_string();
        assert_eq!(
            pre_migration_snapshot_dirs_to_prune(
                &listing,
                "fleets/blog/snapshots/",
                PRE_MIGRATION_SNAPSHOT_KEEP
            ),
            vec![
                "fleets/blog/snapshots/pre-d2/".to_string(),
                "fleets/blog/snapshots/pre-d1/".to_string(),
            ]
        );
        assert!(pre_migration_snapshot_dirs_to_prune(
            "not json",
            "fleets/blog/snapshots/",
            PRE_MIGRATION_SNAPSHOT_KEEP
        )
        .is_empty());
    }
    /// The staged-delivery decision table: a worker live version binding
    /// every migrating database stages; a static/asset-only live version —
    /// or a live worker that never bound a migrating database — diverts
    /// (hold the route across activate→reload→migrate→publish, restore the
    /// old pins on failure); a missing or unreadable live config refuses
    /// with an actionable message, never a blind activation.
    #[test]
    fn staged_delivery_decides_divert_or_refusal() {
        let dbs = vec!["appdb".to_string()];
        // No recorded live config: refuse, naming the remediation.
        let StagedDelivery::Refuse(reason) = decide_staged_delivery(None, &dbs) else {
            panic!("missing live config must refuse");
        };
        assert!(reason.contains("no recorded live config"), "{reason}");
        assert!(reason.contains("no pending migrations"), "{reason}");
        // Static/asset-only live version (no `main`): divert.
        assert_eq!(
            decide_staged_delivery(Some(r#"{"name":"a"}"#), &dbs),
            StagedDelivery::DivertStatic
        );
        // A worker live version that never bound the database: divert like
        // the static case, carrying the missing databases for the log line.
        assert_eq!(
            decide_staged_delivery(
                Some(
                    r#"{"name":"a","main":"w.js","d1_databases":[{"binding":"DB","database_name":"other"}]}"#,
                ),
                &dbs
            ),
            StagedDelivery::DivertUnbound(vec!["appdb".to_string()])
        );
        // A worker live version binding one of two migrating databases:
        // divert, carrying only the missing one for the log line.
        assert_eq!(
            decide_staged_delivery(
                Some(
                    r#"{"name":"a","main":"w.js","d1_databases":[{"binding":"DB","database_name":"appdb"}]}"#,
                ),
                &["appdb".to_string(), "newdb".to_string()],
            ),
            StagedDelivery::DivertUnbound(vec!["newdb".to_string()])
        );
        // A worker live version binding the same database: staged runs.
        assert_eq!(
            decide_staged_delivery(
                Some(
                    r#"{"name":"a","main":"w.js","d1_databases":[{"binding":"DB","database_name":"appdb"}]}"#
                ),
                &dbs
            ),
            StagedDelivery::Staged
        );
        // Nothing to migrate: the staged delivery is a no-op whatever live is.
        assert_eq!(
            decide_staged_delivery(Some(r#"{"name":"a"}"#), &[]),
            StagedDelivery::Staged
        );
        assert_eq!(decide_staged_delivery(None, &[]), StagedDelivery::Staged);
        // An unreadable live config refuses, like a missing one.
        let StagedDelivery::Refuse(reason) = decide_staged_delivery(Some("not json"), &dbs) else {
            panic!("unparsable live config must refuse");
        };
        assert!(reason.contains("does not parse"), "{reason}");
    }
    /// N3: a failed divert restores the old pins without touching the
    /// recorded config (the new config lands only after a successful
    /// post-reload migrate), so a retry with the same pending migrations
    /// decides the divert path again — never `Staged` (which would invoke
    /// against a live node that never bound the database).
    #[test]
    fn a_failed_divert_retries_on_the_divert_path() {
        let dbs = vec!["appdb".to_string()];
        // Worker live, still missing the database: divert again.
        assert_eq!(
            decide_staged_delivery(
                Some(
                    r#"{"name":"a","main":"w.js","d1_databases":[{"binding":"DB","database_name":"other"}]}"#,
                ),
                &dbs
            ),
            StagedDelivery::DivertUnbound(vec!["appdb".to_string()])
        );
        // Static live: divert again.
        assert_eq!(
            decide_staged_delivery(Some(r#"{"name":"a"}"#), &dbs),
            StagedDelivery::DivertStatic
        );
    }
    /// Dead-lock recovery reclaims only a holder that is provably dead: a
    /// known runner-driven id, a closed deployment, the lock row still
    /// naming it, and a stale lock. Any other combination keeps the lock.
    #[test]
    fn dead_lock_recovery_needs_every_guard() {
        assert!(dead_lock_reclaimable(true, true, true, true));
        assert!(!dead_lock_reclaimable(false, true, true, true));
        assert!(!dead_lock_reclaimable(true, false, true, true));
        assert!(!dead_lock_reclaimable(true, true, false, true));
        assert!(!dead_lock_reclaimable(true, true, true, false));
        // Holder ids interpolate into SQL: only `migatt_` alphanumerics.
        assert!(migration_holder_id_valid("migatt_abc123XYZ_9"));
        assert!(!migration_holder_id_valid("migatt_"));
        assert!(!migration_holder_id_valid("other_abc"));
        assert!(!migration_holder_id_valid("migatt_a-b"));
        assert!(!migration_holder_id_valid("migatt_a'; DROP TABLE x; --"));
        // Staleness is 30 minutes past any live run; garbage fails closed.
        let now_ms = chrono::DateTime::parse_from_rfc3339("2026-06-01T00:00:00.000Z")
            .expect("now")
            .timestamp_millis();
        assert!(migration_lock_stale("2020-01-01T00:00:00.000Z", now_ms));
        assert!(!migration_lock_stale("2026-06-01T00:00:00.000Z", now_ms));
        assert!(!migration_lock_stale("not a timestamp", now_ms));
    }
    /// `d1_first_row` reads every `cello d1 execute --json` row shape: the
    /// bare object the CLI returns for a single-row `SELECT` (the shape a
    /// planted stale lock answered live while the old code vetoed on it),
    /// plus the bare-array and `{results}` envelopes. Scalars and empty
    /// arrays are no row, so a lock read that answers one keeps the lock.
    #[test]
    fn d1_first_row_reads_the_cli_row_shapes() {
        // Observed live from the lock read: a bare row object.
        let bare: serde_json::Value = serde_json::from_str(
            r#"{"acquired_at":"2026-12-07T03:00:00.000Z","attempt_id":"migatt_30zs90p1wcm1"}"#,
        )
        .expect("bare row parses");
        let row = d1_first_row(&bare).expect("bare object is the row");
        assert_eq!(
            row.get("attempt_id").and_then(|v| v.as_str()),
            Some("migatt_30zs90p1wcm1")
        );
        // Bare array: the first object wins, an empty one is no row.
        let array: serde_json::Value =
            serde_json::from_str(r#"[{"attempt_id":"migatt_aaa"},{"attempt_id":"migatt_bbb"}]"#)
                .expect("array parses");
        assert_eq!(
            d1_first_row(&array)
                .expect("array row")
                .get("attempt_id")
                .and_then(|v| v.as_str()),
            Some("migatt_aaa")
        );
        assert!(
            d1_first_row(&serde_json::Value::Array(vec![])).is_none(),
            "empty array is no row"
        );
        // `{results}` envelope.
        let enveloped: serde_json::Value =
            serde_json::from_str(r#"{"results":[{"attempt_id":"migatt_ccc"}],"success":true}"#)
                .expect("envelope parses");
        assert_eq!(
            d1_first_row(&enveloped)
                .expect("envelope row")
                .get("attempt_id")
                .and_then(|v| v.as_str()),
            Some("migatt_ccc")
        );
        // Scalars are no row.
        assert!(d1_first_row(&serde_json::Value::Null).is_none());
        assert!(d1_first_row(&serde_json::json!(42)).is_none());
    }

    /// The closed check: a live token vetoes, an in-flight legacy row
    /// vetoes, a terminal row (or no row and no token) frees the lock.
    #[tokio::test]
    async fn dead_lock_recovery_vetoes_live_deployments() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "deadlock",
                slug: "deadlock",
                user_id: "local",
                subdomain: "deadlock.localhost",
                listen: 30120,
                internal: 30121,
            },
        )
        .await
        .expect("seed app");
        // Unknown key with no token: closed (nothing could own it).
        assert!(migration_deployment_closed(&pool, &app.id, "missing").await);
        let row = crate::db::upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Building,
            Some("abc123"),
            "▸ build\n",
        )
        .await
        .expect("deploy row");
        // In-flight legacy row: not closed.
        assert!(!migration_deployment_closed(&pool, &app.id, &row.id).await);
        // A live token vetoes even a terminal row.
        let token = crate::host::cancel::CANCELS.register(&row.id);
        let _ = token;
        crate::db::upsert_deploy(
            &pool,
            Some(&row.id),
            &app.id,
            None,
            DeployStatus::Failed,
            Some("abc123"),
            "ERROR: boom\n",
        )
        .await
        .expect("close row");
        assert!(!migration_deployment_closed(&pool, &app.id, &row.id).await);
        crate::host::cancel::CANCELS.release(&row.id);
        // Terminal row, no token: closed.
        assert!(migration_deployment_closed(&pool, &app.id, &row.id).await);
    }

    /// `cello versions --json` parsing: `current` rows become the restore
    /// pins, the lease's `serving.script_name` the primary — the static
    /// row shape (no proxy, no lease script ambiguity) included.
    #[test]
    fn serving_pins_parse_current_rows_and_lease_primary() {
        // Worker live: app plus proxy pins, lease names the app.
        let (pins, primary) = parse_serving_pins(
            concat!(
                "{\"current\":true,\"script\":\"expe2\",\"version\":\"04d5ab42fa69d1a5\"}\n",
                "{\"current\":false,\"script\":\"expe2\",\"version\":\"374b738cf0dda5ef\"}\n",
                "{\"current\":true,\"script\":\"noite-void-proxy\",\"version\":\"e003e59b0492bb98\"}\n",
                "{\"live\":true,\"node\":\"node_x\",\"serving\":{\"components\":{},\"prefix\":\"p\",\"script_name\":\"expe2\",\"version\":\"04d5ab42fa69d1a5\"},\"stale\":false}\n",
            ),
            "expe2",
        )
        .expect("worker versions parse");
        assert_eq!(
            pins,
            vec![
                ("expe2".to_string(), "04d5ab42fa69d1a5".to_string()),
                (
                    "noite-void-proxy".to_string(),
                    "e003e59b0492bb98".to_string()
                ),
            ]
        );
        assert_eq!(primary, "expe2");
        // Static live: one current row, lease names it.
        let (pins, primary) = parse_serving_pins(
            concat!(
                "{\"current\":true,\"script\":\"expstatic\",\"version\":\"6272102d8ff2a1f2\"}\n",
                "{\"live\":true,\"node\":\"node_y\",\"serving\":{\"script_name\":\"expstatic\"},\"stale\":false}\n",
            ),
            "exp1",
        )
        .expect("static versions parse");
        assert_eq!(
            pins,
            vec![("expstatic".to_string(), "6272102d8ff2a1f2".to_string())]
        );
        assert_eq!(primary, "expstatic");
        // No lease: the staged primary wins when it names a serving script.
        let (pins, primary) = parse_serving_pins(
            "{\"current\":true,\"script\":\"app\",\"version\":\"aaaaaaaaaaaaaaaa\"}\n",
            "app",
        )
        .expect("leaseless versions parse");
        assert_eq!(pins.len(), 1);
        assert_eq!(primary, "app");
        // No serving version at all: bail rather than divert unrestorable.
        assert!(parse_serving_pins("{\"live\":true,\"node\":\"node_z\"}\n", "app").is_err());
        // Ambiguous primary (two scripts, no lease, staged names neither):
        // bail rather than reactivate the wrong pointer.
        assert!(parse_serving_pins(
            concat!(
                "{\"current\":true,\"script\":\"a\",\"version\":\"aaaaaaaaaaaaaaaa\"}\n",
                "{\"current\":true,\"script\":\"b\",\"version\":\"bbbbbbbbbbbbbbbb\"}\n",
            ),
            "other",
        )
        .is_err());
    }

    /// The abort plan pins the restore order: reactivate before reload (so
    /// the reload runs the restored generation), release before push (so
    /// the push republishes the restored route). Nothing activated yet
    /// (capture/activate failure) restores with unhold + push only.
    #[test]
    fn divert_restore_plan_orders_reactivate_reload_release_push() {
        assert_eq!(
            divert_restore_plan(true),
            vec![
                DivertRestoreStep::ReactivateOldPins,
                DivertRestoreStep::ReloadFleet,
                DivertRestoreStep::ReleaseHold,
                DivertRestoreStep::PushRoutes,
            ]
        );
        assert_eq!(
            divert_restore_plan(false),
            vec![
                DivertRestoreStep::ReleaseHold,
                DivertRestoreStep::PushRoutes
            ]
        );
    }
    /// R1: a failed reactivate fails the abort closed — no later step runs
    /// (reloading would load the unmigrated generation, releasing + pushing
    /// would serve it), so the memory hold and the persisted row stay until
    /// a redeploy or a restart. Any other failure still runs the rest, so a
    /// failed push never strands the hold.
    #[test]
    fn abort_skips_everything_after_a_failed_reactivate() {
        for step in [
            DivertRestoreStep::ReactivateOldPins,
            DivertRestoreStep::ReloadFleet,
            DivertRestoreStep::ReleaseHold,
            DivertRestoreStep::PushRoutes,
        ] {
            assert!(
                abort_step_runs(false, step),
                "{step:?} runs when nothing failed"
            );
        }
        assert!(abort_step_runs(true, DivertRestoreStep::ReactivateOldPins));
        for step in [
            DivertRestoreStep::ReloadFleet,
            DivertRestoreStep::ReleaseHold,
            DivertRestoreStep::PushRoutes,
        ] {
            assert!(
                !abort_step_runs(true, step),
                "{step:?} must not run after a failed reactivate"
            );
        }
    }

    /// The snapshot export reads the tenant's own D1 through the same
    /// bucket/endpoint/region invocation shape as the migrate apply: the
    /// fake's argv carries `d1 export`, the database, `--output` and the
    /// fleet flags, and the dump lands at the output path.
    #[tokio::test]
    async fn d1_export_invocation_writes_the_dump_through_cello() {
        let mut cfg = crate::config::config_for_tests();
        let dir = crate::testutil::TempDir::new("noite-snap-export");
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake-cello-tenant-d1.sh");
        std::os::unix::fs::symlink(&fixture, dir.path().join("cello")).unwrap();
        cfg.cello_bin = dir.path().join("cello").to_string_lossy().into_owned();
        let base = std::env::temp_dir().join(format!("noite-snap-exp-{}", crate::models::new_id()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("wrangler.json"), r#"{"name": "a"}"#).unwrap();
        let log_path = dir.path().join("argv.log");
        let _ = std::fs::write(&log_path, "");
        let log_env = log_path.to_string_lossy().into_owned();
        let dir_env = dir.path().to_string_lossy().into_owned();
        let export_sql = dir.path().join("dump.sql");
        std::fs::write(&export_sql, "CREATE TABLE t (id INTEGER);\n").unwrap();
        let export_env = export_sql.to_string_lossy().into_owned();
        let env: Vec<(&str, &str)> = vec![
            ("FAKE_CELLO_LOG", log_env.as_str()),
            ("FAKE_CELLO_DIR", dir_env.as_str()),
            ("FAKE_CELLO_EXPORT_SQL", export_env.as_str()),
        ];
        let cello = crate::host::void_cohost::CelloDeploy {
            cello_bin: cfg.cello_bin.as_str(),
            env: &env,
            bucket: "s3://noite/fleets/snap-export",
            endpoint: "http://rustfs:9000",
            region: "us-east-1",
            timeout: std::time::Duration::from_secs(30),
            sourcemap: None,
        };
        let binding = crate::host::tenant_d1::TenantD1Binding {
            database_name: "demo".to_string(),
            migrations_dir: "migrations".to_string(),
            migrations_table: "d1_migrations".to_string(),
        };
        let out = base.join("demo.sql");
        export_d1_database(&cello, &env, &root, &binding, &out)
            .await
            .expect("export writes the dump");
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "CREATE TABLE t (id INTEGER);\n"
        );
        let argv = std::fs::read_to_string(&log_path).unwrap_or_default();
        for pinned in [
            "d1 export demo",
            "--output",
            "--bucket s3://noite/fleets/snap-export",
            "--endpoint",
            "--region",
        ] {
            assert!(argv.contains(pinned), "{argv}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// One production snapshot run against the fake Cello plus the shared
    /// stateful S3 stub: PUTs land in the stub's object map, listings render
    /// them back. Returns the outcome, the deploy log, the stub's PUT keys
    /// and the fake's argv. `export_fail` breaks the dump, `execute_fail`
    /// hides the database (a first deploy with nothing to snapshot yet).
    async fn run_snapshot_once(
        tag: &str,
        export_fail: bool,
        execute_fail: bool,
        preview: bool,
    ) -> (Result<(), String>, String, Vec<String>, String) {
        let pool = crate::db::connect("sqlite::memory:").await.unwrap();
        let mut cfg = crate::config::config_for_tests();
        let (endpoint, objects) = crate::testutil::spawn_stateful_s3_stub().await;
        cfg.s3_endpoint = endpoint;
        let dir = crate::testutil::TempDir::new(&format!("noite-snap-{tag}"));
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake-cello-tenant-d1.sh");
        std::os::unix::fs::symlink(&fixture, dir.path().join("cello")).unwrap();
        cfg.cello_bin = dir.path().join("cello").to_string_lossy().into_owned();
        if export_fail {
            std::fs::write(dir.path().join("export.fail"), "export blew up").unwrap();
        }
        if execute_fail {
            std::fs::write(dir.path().join("execute.fail"), "no such database").unwrap();
        }
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "snaptest",
                slug: "snaptest",
                user_id: "local",
                subdomain: "snaptest.localhost",
                listen: 30420,
                internal: 30421,
            },
        )
        .await
        .unwrap();
        let target = if preview {
            let env = crate::db::create_environment(
                &pool,
                &cfg,
                crate::db::NewEnvironment {
                    app_id: &app.id,
                    slug: &app.slug,
                    label: "preview",
                    kind: crate::models::EnvironmentKind::Branch,
                    git_ref: "refs/heads/feature",
                    created_by: "local",
                    listen: 30422,
                    internal: 30423,
                },
            )
            .await
            .unwrap();
            DeployTarget::Environment(Box::new(env))
        } else {
            DeployTarget::Production
        };
        let base =
            std::env::temp_dir().join(format!("noite-snap-run-{tag}-{}", crate::models::new_id()));
        let root = base.join("root");
        std::fs::create_dir_all(root.join("migrations")).unwrap();
        std::fs::write(
            root.join("wrangler.json"),
            r#"{"d1_databases": [{"binding": "DB", "database_name": "demo"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("migrations/0001_init.sql"),
            "CREATE TABLE t (id INTEGER);",
        )
        .unwrap();
        let log_path = dir.path().join("argv.log");
        let _ = std::fs::write(&log_path, "");
        let log_env = log_path.to_string_lossy().into_owned();
        let dir_env = dir.path().to_string_lossy().into_owned();
        let env: Vec<(&str, &str)> = vec![
            ("FAKE_CELLO_LOG", log_env.as_str()),
            ("FAKE_CELLO_DIR", dir_env.as_str()),
        ];
        let cello = crate::host::void_cohost::CelloDeploy {
            cello_bin: cfg.cello_bin.as_str(),
            env: &env,
            bucket: "s3://noite/fleets/snaptest",
            endpoint: "http://rustfs:9000",
            region: "us-east-1",
            timeout: std::time::Duration::from_secs(30),
            sourcemap: None,
        };
        let mut progress = Progress {
            pool: &pool,
            app_id: &app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "deploy",
        };
        let scope_key = crate::host::credentials::Scope::app(&app).key();
        // The tmp dir and the snapshot dir both derive from the deploy id,
        // so it carries the test tag: parallel tests never share either.
        let deploy_id = format!("dep-snap-{tag}");
        let outcome = snapshot_production_d1_before_migrate(
            &cello,
            SnapshotInputs {
                cfg: &cfg,
                scope_key: &scope_key,
                app: &app,
                target: &target,
                deploy_id: &deploy_id,
                deploy_root: &root,
                src_dir: &root,
                progress: &mut progress,
            },
        )
        .await
        .map_err(|e| e.to_string());
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(progress.id.clone().unwrap_or_default())
            .fetch_one(&pool)
            .await
            .unwrap_or_default();
        let argv = std::fs::read_to_string(&log_path).unwrap_or_default();
        let keys: Vec<String> = objects
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .filter(|key| !key.starts_with('\u{0}'))
            .cloned()
            .collect();
        let _ = std::fs::remove_dir_all(&base);
        (outcome, log, keys, argv)
    }

    /// Pending files on production upload the dump before any migrate would
    /// apply: the stub S3 holds the snapshot key and the log names it, while
    /// the fake's argv proves the dump read the tenant's own fleet.
    #[tokio::test]
    async fn production_snapshot_uploads_before_migrate_would_apply() {
        let (outcome, log, keys, argv) = run_snapshot_once("prod", false, false, false).await;
        outcome.expect("the snapshot lands");
        assert_eq!(
            keys,
            vec!["fleets/snaptest/snapshots/pre-dep-snap-prod/demo.sql".to_string()],
            "one PUT under the deploy's snapshot dir: {keys:?}"
        );
        assert!(
            log.contains(
                "snapshot: D1 `demo` → fleets/snaptest/snapshots/pre-dep-snap-prod/demo.sql"
            ),
            "{log}"
        );
        assert!(argv.contains("d1 export demo"), "{argv}");
        assert!(!argv.contains("migrations apply"), "{argv}");
    }

    /// A preview migrates its own isolated D1 and never production's: no
    /// export runs and nothing uploads, even with pending files.
    #[tokio::test]
    async fn preview_migration_takes_no_production_snapshot() {
        let (outcome, _, keys, argv) = run_snapshot_once("preview", false, false, true).await;
        outcome.expect("previews skip the snapshot");
        assert!(
            keys.is_empty(),
            "no snapshot upload for a preview: {keys:?}"
        );
        assert!(!argv.contains("d1 export"), "{argv}");
    }

    /// A first deploy has no database until the migrations apply: an
    /// unreachable export against a missing database skips the snapshot
    /// loudly instead of failing the deploy — there is nothing to protect
    /// yet, and the migrate still runs.
    #[tokio::test]
    async fn snapshot_skips_a_database_that_does_not_exist_yet() {
        let (outcome, log, keys, _) = run_snapshot_once("missing", true, true, false).await;
        outcome.expect("a missing database is not a snapshot failure");
        assert!(keys.is_empty(), "nothing to upload: {keys:?}");
        assert!(
            log.contains("has no database yet; nothing to snapshot"),
            "{log}"
        );
    }

    /// A reachable database that refuses the export fails the deploy with
    /// nothing activated: migrating without the safety net is not an option.
    #[tokio::test]
    async fn snapshot_export_failure_fails_the_deploy() {
        let (outcome, _, keys, _) = run_snapshot_once("export-fail", true, false, false).await;
        let err = outcome.expect_err("a failed export fails the deploy");
        assert!(
            err.contains("pre-migration snapshot export failed"),
            "{err}"
        );
        assert!(keys.is_empty(), "no partial snapshot left behind: {keys:?}");
    }

    /// The v2 driver, standing in where the real Cello would run: a fake
    /// [`AttemptExecutor`] that walks the generation fence exactly like the
    /// legacy stages do (Checking → Staging → Migrating → Activating, then
    /// the guarded activation), so trigger → queued → driven → serving is
    /// deterministic without a fleet.
    mod driver {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        use super::super::{
            drive_ready_targets_with, gate_bundle, AttemptExecutor, BundleGate, DeployTarget,
            DeployTrigger, DriveReport, LogState, PreparedAttempt, ProcMap,
        };
        use crate::api::tests::Harness;
        use crate::deployment_target::{
            advance_desired, ensure_preview_target, ensure_production_target, get_deployment,
            get_target, transition, try_activate, AdvanceOutcome, TargetDeployStatus, TargetIntent,
            TransitionOutcome,
        };

        const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        #[derive(Debug, Default)]
        struct FakeExecutor {
            walked: Mutex<Vec<(String, DeployTrigger)>>,
        }

        #[async_trait::async_trait]
        impl AttemptExecutor for FakeExecutor {
            async fn execute(
                &self,
                pool: &sqlx::SqlitePool,
                _cfg: &crate::config::Config,
                _procs: &ProcMap,
                _logs: &LogState,
                prepared: PreparedAttempt,
            ) -> anyhow::Result<()> {
                // The prepared row is already `Building` (the claim); walk it
                // through the remaining stages exactly as the legacy pipeline
                // would, then flip the route through the guarded activation.
                let fence = &prepared.fence;
                for next in [
                    TargetDeployStatus::Checking,
                    TargetDeployStatus::Staging,
                    TargetDeployStatus::Migrating,
                ] {
                    let outcome = transition(
                        pool,
                        &fence.target_id,
                        &fence.deployment_id,
                        fence.generation,
                        next,
                        None,
                    )
                    .await?;
                    assert_eq!(outcome, TransitionOutcome::Applied, "{next:?} must apply");
                }
                assert_eq!(
                    transition(
                        pool,
                        &fence.target_id,
                        &fence.deployment_id,
                        fence.generation,
                        TargetDeployStatus::Activating,
                        None,
                    )
                    .await?,
                    TransitionOutcome::Applied
                );
                assert!(
                    try_activate(
                        pool,
                        &fence.target_id,
                        &fence.deployment_id,
                        fence.generation,
                        None
                    )
                    .await?
                    .is_applied(),
                    "the current generation activates"
                );
                self.walked
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((prepared.sha.clone(), prepared.trigger));
                Ok(())
            }
        }

        /// A harness whose S3 is the stateful stub, so tests lay tip bundles
        /// exactly where the push path would (`git/<slug>/<ref>/<sha>.bundle`).
        async fn driver_harness() -> (Harness, Arc<Mutex<BTreeMap<String, String>>>) {
            let (endpoint, objects) = crate::testutil::spawn_stateful_s3_stub().await;
            let harness = Harness::with_config(|cfg| {
                cfg.s3_endpoint = endpoint.clone();
                cfg.s3_public_endpoint = endpoint;
            })
            .await;
            crate::deployment_target::store::apply_schema(&harness.state.pool)
                .await
                .expect("targets schema");
            (harness, objects)
        }

        fn bundle_key(slug: &str, git_ref: &str, sha: &str) -> String {
            format!("git/{slug}/{git_ref}/{sha}.bundle")
        }

        /// Trigger → queued → driven → serving: the driver claims the queued
        /// row, proves the mirror holds the bundle, and walks it to the
        /// serving pointer through the guarded writers.
        #[tokio::test]
        async fn driver_drives_queued_attempt_to_serving() {
            let (harness, objects) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("driven").await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced {
                generation,
                deployment_id,
            } = advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance")
            else {
                panic!("first advance must allocate");
            };
            objects.lock().unwrap().insert(
                bundle_key(&app.slug, "refs/heads/main", SHA_A),
                "bundle-bytes".to_string(),
            );
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 1
                }
            );
            assert_eq!(
                *executor.walked.lock().unwrap(),
                vec![(SHA_A.to_string(), DeployTrigger::Explicit)]
            );
            let row = get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.status, TargetDeployStatus::Serving);
            assert_eq!(row.generation, generation);
            let target = get_target(pool, &target.id)
                .await
                .expect("read")
                .expect("target");
            assert_eq!(target.serving_sha.as_deref(), Some(SHA_A));
            assert_eq!(
                target.serving_deployment_id.as_deref(),
                Some(deployment_id.as_str())
            );
        }

        /// A stop between claim and pipeline start ends the attempt
        /// cancelled: the token is registered when the row is created, so
        /// the endpoint signals a live run instead of closing the row
        /// itself (which the run would then fail on).
        #[tokio::test]
        async fn stop_between_claim_and_pipeline_start_cancels() {
            let (harness, objects) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("stopgap").await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                    .await
                    .expect("advance")
            else {
                panic!("first advance must allocate");
            };
            objects.lock().unwrap().insert(
                bundle_key(&app.slug, "refs/heads/main", SHA_A),
                "bundle-bytes".to_string(),
            );
            let row = get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("queued row");
            let prepared = super::super::prepare_attempt(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.deploying,
                &row,
            )
            .await
            .expect("prepare")
            .expect("drivable");
            let deploy_id = prepared
                .deploy_id
                .clone()
                .expect("claim pre-creates the row");
            // The stop lands before the pipeline starts: a live token
            // answers, so the endpoint signals instead of closing the row
            // itself.
            assert_eq!(
                crate::host::cancel::CANCELS.cancel(&deploy_id),
                crate::host::cancel::CancelOutcome::Signalled
            );
            assert!(prepared
                .early_cancel
                .as_ref()
                .is_some_and(|token| token.is_cancelled()));
            // The pipeline observes the tripped token at its first step: the
            // attempt closes as cancelled, never failed.
            let mut progress = super::super::Progress {
                pool,
                app_id: &app.id,
                cancel: prepared.early_cancel.clone(),
                environment_id: None,
                sha: Some(SHA_A.to_string()),
                id: Some(deploy_id.clone()),
                step: "fetch",
            };
            progress
                .fail(&anyhow::anyhow!(crate::host::cancel::CANCELLED))
                .await
                .expect("record the stop");
            crate::host::target_fence::fail(
                pool,
                &prepared.fence,
                true,
                crate::host::cancel::CANCELLED,
            )
            .await;
            let closed = get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(closed.status, TargetDeployStatus::Cancelled);
            let v1 = crate::db::get_deploy(pool, &app.id, &deploy_id)
                .await
                .expect("read")
                .expect("v1 row");
            assert_eq!(v1.status, crate::models::DeployStatus::Cancelled);
            crate::host::cancel::CANCELS.release(&deploy_id);
        }

        /// A duplicate tip run leaves no row at all: the fence coalesces
        /// onto the in-flight attempt before any row exists, so neither
        /// `prepare_rollback` nor `sweep_needs_tip` ever sees a phantom
        /// success for the SHA.
        #[tokio::test]
        async fn skip_same_sha_creates_no_row() {
            let (harness, _objects) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("skipless").await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { .. } =
                advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                    .await
                    .expect("advance")
            else {
                panic!("first advance must allocate");
            };
            let app_id = app.id.clone();
            let key = format!("git/{}/refs/heads/main/{SHA_A}.bundle", app.slug);
            let claim = super::super::claim_owned(&harness.state.deploying, &app.id)
                .await
                .expect("claim");
            super::super::run_pipeline(
                pool,
                &harness.state.config,
                &harness.state.procs,
                &harness.state.logs,
                app,
                super::super::DeployTarget::Production,
                &key,
                "refs/heads/main",
                Some(SHA_A),
                DeployTrigger::Tip,
                None,
                None,
                claim,
                super::super::EnterMode::Auto,
            )
            .await;
            // A duplicate tip run leaves no row at all: the fence coalesces
            // onto the in-flight attempt before any row exists, so neither
            // `prepare_rollback` nor `sweep_needs_tip` ever sees a phantom
            // success for the SHA.
            let recent = crate::db::latest_deploy_status(pool, &app_id)
                .await
                .expect("read");
            assert!(recent.is_empty(), "got {recent:?}");
            assert!(crate::db::get_success_deploy(pool, &app_id, SHA_A, None)
                .await
                .expect("read")
                .is_none());
        }

        /// A tip run for the already-live SHA leaves no row and closes the
        /// attempt it advanced: nothing built, so neither the v1 history nor
        /// the attempt stays open behind the duplicate run.
        #[tokio::test]
        async fn already_at_sha_creates_no_row_and_closes_attempt() {
            let (harness, _objects) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("alreadyat").await;
            crate::db::mark_deploy_live(pool, &app.id, None, SHA_A)
                .await
                .expect("mark live");
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let app_id = app.id.clone();
            let key = format!("git/{}/refs/heads/main/{SHA_A}.bundle", app.slug);
            let claim = super::super::claim_owned(&harness.state.deploying, &app.id)
                .await
                .expect("claim");
            super::super::run_pipeline(
                pool,
                &harness.state.config,
                &harness.state.procs,
                &harness.state.logs,
                app,
                super::super::DeployTarget::Production,
                &key,
                "refs/heads/main",
                Some(SHA_A),
                DeployTrigger::Tip,
                None,
                None,
                claim,
                super::super::EnterMode::Auto,
            )
            .await;
            let recent = crate::db::latest_deploy_status(pool, &app_id)
                .await
                .expect("read");
            assert!(recent.is_empty(), "got {recent:?}");
            assert!(crate::db::get_success_deploy(pool, &app_id, SHA_A, None)
                .await
                .expect("read")
                .is_none());
            // The fresh attempt the run advanced closes as superseded: the
            // target already serves this commit, so the generation will never
            // drive.
            let attempt: Option<(String, String)> = sqlx::query_as(
                "SELECT id, status FROM target_deployment WHERE target_id = ? \
                 ORDER BY generation DESC LIMIT 1",
            )
            .bind(&target.id)
            .fetch_optional(pool)
            .await
            .expect("read");
            let (id, status) = attempt.expect("the run advanced an attempt");
            assert_eq!(status, TargetDeployStatus::Superseded.as_str(), "{id}");
        }

        /// The gate's four outcomes: a listed bundle is ready; a healthy
        /// but empty listing with a push mirror too cold to judge stays
        /// queued instead of failing; a failed mirror sync reads as a
        #[tokio::test]
        async fn gate_bundle_names_the_four_outcomes() {
            let (harness, objects) = driver_harness().await;
            let cfg = &harness.state.config;
            objects.lock().unwrap().insert(
                bundle_key("gate", "refs/heads/main", SHA_A),
                "bundle-bytes".to_string(),
            );
            assert_eq!(
                gate_bundle(cfg, &harness.state.wal, "gate", "refs/heads/main", SHA_A).await,
                BundleGate::Ready(bundle_key("gate", "refs/heads/main", SHA_A))
            );
            // Healthy listing, absent key, cold push mirror: not final.
            assert_eq!(
                gate_bundle(cfg, &harness.state.wal, "gate", "refs/heads/main", SHA_B).await,
                BundleGate::NotFinal
            );
            // A mirror sync failure reads as a store outage: unavailable.
            let mut offline = (**cfg).clone();
            offline.s3_endpoint = "http://127.0.0.1:1".to_string();
            let wal_offline = crate::host::git_store::build_wal(&offline);
            assert_eq!(
                gate_bundle(cfg, &wal_offline, "gate", "refs/heads/main", SHA_B).await,
                BundleGate::StoreUnavailable
            );
            // An unreadable endpoint is a store outage: unavailable.
            assert_eq!(
                gate_bundle(
                    &offline,
                    &harness.state.wal,
                    "gate",
                    "refs/heads/main",
                    SHA_A
                )
                .await,
                BundleGate::StoreUnavailable
            );
        }

        /// A superseded row never drives: after a newer SHA advances, only
        /// the current generation's row is prepared, and the stale row is
        /// never handed to the pipeline.
        #[tokio::test]
        async fn driver_never_drives_superseded_rows() {
            let (harness, objects) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("superseded").await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced {
                deployment_id: old_id,
                ..
            } = advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance aaa")
            else {
                panic!("must allocate");
            };
            let AdvanceOutcome::Advanced {
                deployment_id: new_id,
                ..
            } = advance_desired(pool, &target.id, SHA_B, TargetIntent::Deploy)
                .await
                .expect("advance bbb")
            else {
                panic!("newer SHA must allocate");
            };
            objects.lock().unwrap().insert(
                bundle_key(&app.slug, "refs/heads/main", SHA_B),
                "bundle-bytes".to_string(),
            );
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 1
                }
            );
            assert_eq!(
                *executor.walked.lock().unwrap(),
                vec![(SHA_B.to_string(), DeployTrigger::Explicit)]
            );
            assert_eq!(
                get_deployment(pool, &old_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Superseded
            );
            assert_eq!(
                get_deployment(pool, &new_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Serving
            );
        }

        /// Only rollbacks fail fast on a missing bundle: their SHA is
        /// historical, so a healthy listing without its tip bundle (every
        /// push prunes superseded bundles via `prune_old_bundles`) plus
        /// synced mirrors that cannot serve it is final. The driver closes
        /// the attempt as failed with the recovery instruction, so the
        /// next status read explains it instead of polling a row the idle
        /// driver will never drive.
        #[tokio::test]
        async fn driver_fails_a_bundleless_rollback_fast() {
            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("pruned").await;
            let work = std::path::PathBuf::from(&harness.state.config.work_dir);
            // Warm mirrors with real history not containing the rollback
            // SHA: the production shape. (A push mirror too cold to judge
            // would stay queued instead — see
            // `rollback_waits_out_a_cold_push_mirror`.)
            let _ = seed_linear_mirror(&work, &app.slug).await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            // Healthy store, no bundle: the previous push pruned it.
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, SHA_A, TargetIntent::Rollback)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 0
                }
            );
            assert!(executor.walked.lock().unwrap().is_empty());
            let row = get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.status, TargetDeployStatus::Failed);
            let error = row.error.expect("a failed attempt names its cause");
            assert!(
                error.contains(&SHA_A[..12])
                    && error.contains("the rollback target is unavailable"),
                "actionable cause, got: {error}"
            );
        }
        /// R2(a): a row surviving to boot is the last good pins, never a
        /// stale marker. A failing reactivate keeps the row and re-holds
        /// the route (the target keeps answering 503); the next boot
        /// reactivates the row's pins and clears the row — with no
        /// in-flight attempt anywhere in either leg.
        #[tokio::test]
        async fn boot_restore_reactivates_last_good_pins_and_holds_on_failure() {
            let fixture_dir =
                std::env::temp_dir().join(format!("noite-divert-boot-{}", crate::models::new_id()));
            std::fs::create_dir_all(&fixture_dir).expect("temp dir");
            let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/fake-cello-divert.sh");
            std::os::unix::fs::symlink(&fixture, fixture_dir.join("cello"))
                .expect("symlink fake cello");
            let harness = Harness::with_config(|cfg| {
                cfg.cello_bin = fixture_dir.join("cello").to_string_lossy().into_owned();
                cfg.caddy_admin_url = "http://127.0.0.1:9".into();
                cfg.routes_path = fixture_dir
                    .join("routes.json")
                    .to_string_lossy()
                    .into_owned();
            })
            .await;
            crate::deployment_target::store::apply_schema(&harness.state.pool)
                .await
                .expect("targets schema");
            let pool = &harness.state.pool;
            let app = harness.seed_app("divertrestore").await;
            crate::db::mark_deploy_live(
                pool,
                &app.id,
                None,
                "0000000000000000000000000000000000000000",
            )
            .await
            .expect("mark live");
            let host = format!(
                "divertrestore.{}",
                harness.state.config.tenant_bases()[0].to_lowercase()
            );
            // Sanity: the table carries the route while the target is open.
            crate::host::edge_table::push_routes(pool, &harness.state.config)
                .await
                .expect("push");
            let raw = std::fs::read_to_string(fixture_dir.join("routes.json"))
                .expect("route table written");
            let table: crate::host::edge_table::EdgeTable =
                serde_json::from_str(&raw).expect("route table");
            assert!(
                table.exact.contains_key(&host),
                "{host} must route while the target is open"
            );
            crate::deployment_target::record_divert_hold(
                pool,
                &format!("app:{}", app.id),
                &app.id,
                None,
                r#"[["w","good"]]"#,
                "w",
            )
            .await
            .expect("record");
            // A failing reactivate keeps the row and re-holds the route.
            std::fs::write(fixture_dir.join("activate.fail"), "boom").expect("fail file");
            super::super::restore_interrupted_diverts(pool, &harness.state.config).await;
            assert_eq!(
                crate::deployment_target::list_divert_holds(pool)
                    .await
                    .expect("list")
                    .len(),
                1,
                "a failed reactivate keeps the row"
            );
            crate::host::edge_table::push_routes(pool, &harness.state.config)
                .await
                .expect("push");
            let raw = std::fs::read_to_string(fixture_dir.join("routes.json"))
                .expect("route table written");
            let table: crate::host::edge_table::EdgeTable =
                serde_json::from_str(&raw).expect("route table");
            assert!(
                !table.exact.contains_key(&host),
                "{host} must stay held (503) after a failed reactivate"
            );
            // The next boot reactivates the row's pins and clears the row.
            std::fs::remove_file(fixture_dir.join("activate.fail")).expect("clear fail file");
            super::super::restore_interrupted_diverts(pool, &harness.state.config).await;
            assert!(
                crate::deployment_target::list_divert_holds(pool)
                    .await
                    .expect("list")
                    .is_empty(),
                "a successful reactivate clears the row"
            );
            let argv = std::fs::read_to_string(fixture_dir.join("argv.log")).unwrap_or_default();
            assert!(
                argv.lines().any(|line| line.starts_with("activate ")
                    && line.contains("w=good")
                    && line.contains("--primary w")),
                "boot reactivates the row's last good pins, got: {argv}"
            );
            crate::host::edge_table::release_target(&crate::host::edge_table::HeldTarget::App(
                app.id.clone(),
            ));
            let _ = std::fs::remove_dir_all(&fixture_dir);
        }

        /// R2(b): a divert starting on a row inherits the row's pins — the
        /// current pointer may already be the failed generation — and never
        /// captures or overwrites the row. The resolved pins are what a
        /// later failure reactivates, so they must be the last good ones.
        #[tokio::test]
        async fn divert_inherits_row_pins_without_capturing_or_overwriting() {
            let pool = crate::db::connect("sqlite::memory:")
                .await
                .expect("memory db");
            crate::deployment_target::store::apply_schema(&pool)
                .await
                .expect("targets schema");

            let dir = std::env::temp_dir()
                .join(format!("noite-divert-inherit-{}", crate::models::new_id()));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/fake-cello-divert.sh");
            std::os::unix::fs::symlink(&fixture, dir.join("cello")).expect("symlink fake cello");
            // The pointer serves a failed generation the row must not pick up.
            std::fs::write(
                dir.join("versions.json"),
                r#"{"script":"w","version":"failed","current":true,"serving":{"script_name":"w"}}"#,
            )
            .expect("versions fixture");
            crate::deployment_target::record_divert_hold(
                &pool,
                "app:hold-inherit",
                "app-hold-inherit",
                None,
                r#"[["w","good"]]"#,
                "w",
            )
            .await
            .expect("record");
            let resolved = super::super::inherited_divert_pins(&pool, "app:hold-inherit")
                .await
                .expect("resolve");
            assert_eq!(
                resolved,
                Some((vec![("w".to_string(), "good".to_string())], "w".to_string())),
                "the row's last good pins win over the current pointer"
            );
            assert!(
                !dir.join("argv.log").exists(),
                "resolving inherited pins never shells out to capture"
            );
            let row = crate::deployment_target::get_divert_hold(&pool, "app:hold-inherit")
                .await
                .expect("read")
                .expect("row survives");
            assert_eq!(row.pins_json, r#"[["w","good"]]"#);
            assert_eq!(
                super::super::inherited_divert_pins(&pool, "app:missing")
                    .await
                    .expect("resolve"),
                None,
                "no row means capture-and-record as before"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// R2(c): only the deploy that created a hold releases it on its
        /// early-failure paths. An inherited hold (no fresh record, but a
        /// hold and pins from the row) restores instead; without a divert
        /// the release is a no-op as before.
        #[test]
        fn activate_failure_restores_only_inherited_holds() {
            use crate::host::edge_table::{HeldTarget, RouteHold};
            let pins = Some((vec![("w".to_string(), "good".to_string())], "w".to_string()));
            let held = RouteHold::hold(HeldTarget::App("predicate-test-target".to_string()));
            let route_hold = Some(held);
            let no_hold: Option<RouteHold> = None;
            assert!(super::super::activate_failure_restores_inherited_hold(
                false,
                &route_hold,
                &pins
            ));
            assert!(!super::super::activate_failure_restores_inherited_hold(
                true,
                &route_hold,
                &pins
            ));
            assert!(!super::super::activate_failure_restores_inherited_hold(
                false, &no_hold, &pins
            ));
            assert!(!super::super::activate_failure_restores_inherited_hold(
                false,
                &route_hold,
                &None
            ));
        }

        /// A deploy whose bundle simply hasn't landed yet stays queued:
        /// reconcile and trigger paths queue the row before the mirror
        /// push lays the bundle, and failing it would record a spurious
        /// failure for every mirrored push. Once the bundle appears the
        /// next tick drives it.
        #[tokio::test]
        async fn driver_holds_deploy_rows_until_the_bundle_lands() {
            let (harness, objects) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("landing").await;
            let work = std::path::PathBuf::from(&harness.state.config.work_dir);
            // Warm mirrors without the deploy SHA: the first tick reads a
            // true Missing (not a cold mirror), and still waits.
            let _ = seed_linear_mirror(&work, &app.slug).await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            // No bundle yet: the row waits, it does not fail.
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 0
                }
            );
            assert!(executor.walked.lock().unwrap().is_empty());
            assert_eq!(
                get_deployment(pool, &deployment_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Queued
            );
            // The mirror push lands the bundle: the next tick drives it.
            objects.lock().unwrap().insert(
                bundle_key(&app.slug, "refs/heads/main", SHA_A),
                "bundle-bytes".to_string(),
            );
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 1
                }
            );
            assert_eq!(
                get_deployment(pool, &deployment_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Serving
            );
        }

        /// A deploy row that outlives the missing-bundle grace closes as
        /// failed: the commit provably never reached the ref, so leaving
        /// it queued would wedge it the way rollbacks used to wedge.
        #[tokio::test]
        async fn driver_fails_graceless_deploy_rows() {
            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("graceless").await;
            let work = std::path::PathBuf::from(&harness.state.config.work_dir);
            // Warm mirrors without the deploy SHA: a true Missing, final
            // once the row outlives the grace.
            let _ = seed_linear_mirror(&work, &app.slug).await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            // Older than the default 15-minute grace, and still no bundle.
            sqlx::query("UPDATE target_deployment SET created_at = ? WHERE id = ?")
                .bind("2020-01-01T00:00:00.000Z")
                .bind(&deployment_id)
                .execute(pool)
                .await
                .expect("backdate");
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 0
                }
            );
            assert!(executor.walked.lock().unwrap().is_empty());
            let row = get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.status, TargetDeployStatus::Failed);
            let error = row.error.expect("a failed attempt names its cause");
            assert!(
                error.contains(&SHA_A[..12])
                    && error.contains("never reached refs/heads/main")
                    && error.contains("15 min"),
                "actionable cause, got: {error}"
            );
        }

        /// Inside the grace the row still waits: a row created a minute
        /// ago with no bundle yet is the normal reconcile-before-mirror
        /// ordering, not a failure.
        #[tokio::test]
        async fn driver_holds_deploy_rows_inside_the_grace() {
            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("ingrace").await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            let recent = (chrono::Utc::now() - chrono::Duration::seconds(60))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            sqlx::query("UPDATE target_deployment SET created_at = ? WHERE id = ?")
                .bind(&recent)
                .bind(&deployment_id)
                .execute(pool)
                .await
                .expect("backdate");
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 0
                }
            );
            assert!(executor.walked.lock().unwrap().is_empty());
            assert_eq!(
                get_deployment(pool, &deployment_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Queued
            );
        }

        /// A store outage only defers the close: even a row far older than
        /// `missing_bundle_grace_s` stays queued while the listing itself
        /// fails (wall-clock age keeps accruing, so it would close on the
        /// first healthy tick). It drives, or fails on its merits, once
        /// the store answers again.
        #[tokio::test]
        async fn driver_retries_aged_rows_through_a_store_outage() {
            let harness = Harness::with_config(|cfg| {
                cfg.s3_endpoint = "http://127.0.0.1:1".to_string();
                cfg.s3_public_endpoint = "http://127.0.0.1:1".to_string();
            })
            .await;
            crate::deployment_target::store::apply_schema(&harness.state.pool)
                .await
                .expect("targets schema");
            let pool = &harness.state.pool;
            let app = harness.seed_app("oldoutage").await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            sqlx::query("UPDATE target_deployment SET created_at = ? WHERE id = ?")
                .bind("2020-01-01T00:00:00.000Z")
                .bind(&deployment_id)
                .execute(pool)
                .await
                .expect("backdate");
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 0
                }
            );
            assert!(executor.walked.lock().unwrap().is_empty());
            assert_eq!(
                get_deployment(pool, &deployment_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Queued
            );
        }

        /// A deploy that outlives the grace with no resolvable ref closes
        /// too: when the push mirror has nothing to judge (a first mirror
        /// push that never arrives), the commit provably never reached the
        /// runner, so staying queued would wedge it silently. Rollbacks in
        /// the same state keep waiting (see
        /// `rollback_waits_out_a_cold_push_mirror`).
        #[tokio::test]
        async fn driver_fails_graceless_deploys_without_a_ref() {
            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("noref").await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            // No mirrors at all, and older than the default grace: the
            // sync rebuilds nothing from the empty store, so there is no
            // ref to judge — and the row is old enough to call it final.
            sqlx::query("UPDATE target_deployment SET created_at = ? WHERE id = ?")
                .bind("2020-01-01T00:00:00.000Z")
                .bind(&deployment_id)
                .execute(pool)
                .await
                .expect("backdate");
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 0
                }
            );
            assert!(executor.walked.lock().unwrap().is_empty());
            let row = get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.status, TargetDeployStatus::Failed);
            let error = row.error.expect("a failed attempt names its cause");
            assert!(
                error.contains(&SHA_A[..12]) && error.contains("never reached"),
                "actionable cause, got: {error}"
            );
        }

        /// A store outage still retries: when the listing itself fails the
        /// driver cannot tell "pruned" from "unreachable", so the row stays
        /// queued for a later tick instead of failing.
        #[tokio::test]
        async fn driver_retries_queued_rows_through_a_store_outage() {
            let harness = Harness::with_config(|cfg| {
                cfg.s3_endpoint = "http://127.0.0.1:1".to_string();
                cfg.s3_public_endpoint = "http://127.0.0.1:1".to_string();
            })
            .await;
            crate::deployment_target::store::apply_schema(&harness.state.pool)
                .await
                .expect("targets schema");
            let pool = &harness.state.pool;
            let app = harness.seed_app("outage").await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, SHA_A, TargetIntent::Rollback)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 0
                }
            );
            assert!(executor.walked.lock().unwrap().is_empty());
            assert_eq!(
                get_deployment(pool, &deployment_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Queued
            );
        }

        /// A rollback past the previous push still drives when the local
        /// bare mirror holds the SHA: the pipeline skips the S3 download
        /// on a warm mirror, so the driver's gate accepts the mirror as
        /// proof instead of demanding the pruned tip bundle.
        #[tokio::test]
        async fn rollback_to_a_pruned_sha_drives_from_the_warm_mirror() {
            use std::time::Duration;

            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("warmmirror").await;
            // A real commit in the app's bare mirror, the way the receive
            // path leaves history behind: no S3 bundle is laid for it.
            let src = harness.dir.join("src");
            std::fs::create_dir_all(&src).expect("src dir");
            std::fs::write(src.join("index.txt"), "warm").expect("write");
            async fn git(src: &std::path::Path, args: Vec<String>) -> String {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                crate::host::exec::run_cmd(
                    "git",
                    &refs,
                    Some(src),
                    &[("GIT_CONFIG_NOSYSTEM", "1")],
                    Duration::from_secs(30),
                )
                .await
                .expect("git")
            }
            git(
                &src,
                vec!["init".to_string(), "-b".to_string(), "main".to_string()],
            )
            .await;
            git(&src, vec!["add".to_string(), ".".to_string()]).await;
            git(
                &src,
                vec![
                    "-c".to_string(),
                    "user.email=test@example.com".to_string(),
                    "-c".to_string(),
                    "user.name=test".to_string(),
                    "commit".to_string(),
                    "-m".to_string(),
                    "warm".to_string(),
                ],
            )
            .await;
            let sha = git(&src, vec!["rev-parse".to_string(), "HEAD".to_string()]).await;
            let sha = sha.trim().to_lowercase();
            assert_eq!(sha.len(), 40, "a real commit SHA, got {sha:?}");
            // Both mirrors, the way the receive path leaves them: the push
            // mirror keeps the real refs, the deploy mirror the objects the
            // pipeline reads.
            let work = std::path::PathBuf::from(&harness.state.config.work_dir);
            for dir in ["repos", "git-http"] {
                let bare = work.join(dir).join(format!("{}.git", app.slug));
                std::fs::create_dir_all(bare.parent().expect("mirror dir")).expect("mirror dir");
                crate::host::exec::run_cmd(
                    "git",
                    &[
                        "clone",
                        "--bare",
                        &src.to_string_lossy(),
                        &bare.to_string_lossy(),
                    ],
                    None,
                    &[("GIT_CONFIG_NOSYSTEM", "1")],
                    Duration::from_secs(30),
                )
                .await
                .expect("clone bare");
            }
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, &sha, TargetIntent::Rollback)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 1
                }
            );
            assert_eq!(
                *executor.walked.lock().unwrap(),
                vec![(sha.clone(), DeployTrigger::Rollback)]
            );
            assert_eq!(
                get_deployment(pool, &deployment_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Serving
            );
        }

        /// Both mirrors seeded the way the receive path leaves them: the
        /// push mirror (`git-http/<slug>.git`) holds the real pushed refs
        /// and the deploy mirror (`repos/<slug>.git`) holds the same
        /// objects. No S3 bundle is laid for either commit.
        /// Returns `(main_sha, feature_sha)` for a `main` tip with
        /// `refs/heads/feature` one commit ahead.
        async fn seed_mirror_with_branch(
            work_dir: &std::path::Path,
            slug: &str,
        ) -> (String, String) {
            use std::time::Duration;

            async fn git(dir: &std::path::Path, args: Vec<String>) -> String {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                crate::host::exec::run_cmd(
                    "git",
                    &refs,
                    Some(dir),
                    &[("GIT_CONFIG_NOSYSTEM", "1")],
                    Duration::from_secs(30),
                )
                .await
                .expect("git")
            }
            let src = work_dir.join(format!("{slug}-src"));
            std::fs::create_dir_all(&src).expect("src dir");
            std::fs::write(src.join("index.txt"), "base").expect("write");
            git(
                &src,
                vec!["init".to_string(), "-b".to_string(), "main".to_string()],
            )
            .await;
            git(&src, vec!["add".to_string(), ".".to_string()]).await;
            git(
                &src,
                vec![
                    "-c".to_string(),
                    "user.email=test@example.com".to_string(),
                    "-c".to_string(),
                    "user.name=test".to_string(),
                    "commit".to_string(),
                    "-m".to_string(),
                    "base".to_string(),
                ],
            )
            .await;
            git(
                &src,
                vec![
                    "checkout".to_string(),
                    "-b".to_string(),
                    "feature".to_string(),
                ],
            )
            .await;
            std::fs::write(src.join("index.txt"), "feature").expect("write");
            git(&src, vec!["add".to_string(), ".".to_string()]).await;
            git(
                &src,
                vec![
                    "-c".to_string(),
                    "user.email=test@example.com".to_string(),
                    "-c".to_string(),
                    "user.name=test".to_string(),
                    "commit".to_string(),
                    "-m".to_string(),
                    "feature".to_string(),
                ],
            )
            .await;
            let main_sha = git(&src, vec!["rev-parse".to_string(), "main".to_string()]).await;
            let feature_sha = git(&src, vec!["rev-parse".to_string(), "feature".to_string()]).await;
            // Both mirrors, the way the receive path leaves them: the push
            // mirror keeps the real refs, the deploy mirror the objects the
            // pipeline reads.
            for dir in ["repos", "git-http"] {
                let bare = work_dir.join(dir).join(format!("{slug}.git"));
                std::fs::create_dir_all(bare.parent().expect("mirror dir")).expect("mirror dir");
                let (src_s, bare_s) = (
                    src.to_string_lossy().into_owned(),
                    bare.to_string_lossy().into_owned(),
                );
                git(
                    work_dir,
                    vec![
                        "-c".to_string(),
                        "protocol.file.allow=always".to_string(),
                        "clone".to_string(),
                        "--bare".to_string(),
                        src_s,
                        bare_s,
                    ],
                )
                .await;
            }
            (
                main_sha.trim().to_lowercase(),
                feature_sha.trim().to_lowercase(),
            )
        }

        /// Three linear commits on `main` in both mirrors, the way the
        /// receive path leaves them: no S3 bundle is laid for any of them.
        /// Returns `(a, b, c)` oldest first.
        async fn seed_linear_mirror(
            work_dir: &std::path::Path,
            slug: &str,
        ) -> (String, String, String) {
            use std::time::Duration;

            async fn git(dir: &std::path::Path, args: Vec<String>) -> String {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                crate::host::exec::run_cmd(
                    "git",
                    &refs,
                    Some(dir),
                    &[("GIT_CONFIG_NOSYSTEM", "1")],
                    Duration::from_secs(30),
                )
                .await
                .expect("git")
            }
            let src = work_dir.join(format!("{slug}-linear-src"));
            std::fs::create_dir_all(&src).expect("src dir");
            git(
                &src,
                vec!["init".to_string(), "-b".to_string(), "main".to_string()],
            )
            .await;
            // A closure would borrow `src` while its future outlives the
            // call; the per-commit helper below takes the dir instead.
            async fn commit_one(dir: &std::path::Path, body: &str) -> String {
                use std::time::Duration;
                async fn git(dir: &std::path::Path, args: Vec<String>) -> String {
                    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    crate::host::exec::run_cmd(
                        "git",
                        &refs,
                        Some(dir),
                        &[("GIT_CONFIG_NOSYSTEM", "1")],
                        Duration::from_secs(30),
                    )
                    .await
                    .expect("git")
                }
                std::fs::write(dir.join("index.txt"), body).expect("write");
                git(dir, vec!["add".to_string(), ".".to_string()]).await;
                git(
                    dir,
                    vec![
                        "-c".to_string(),
                        "user.email=test@example.com".to_string(),
                        "-c".to_string(),
                        "user.name=test".to_string(),
                        "commit".to_string(),
                        "-m".to_string(),
                        body.to_string(),
                    ],
                )
                .await;
                git(dir, vec!["rev-parse".to_string(), "HEAD".to_string()]).await
            }
            let a = commit_one(&src, "a").await;
            let b = commit_one(&src, "b").await;
            let c = commit_one(&src, "c").await;
            for dir in ["repos", "git-http"] {
                let bare = work_dir.join(dir).join(format!("{slug}.git"));
                std::fs::create_dir_all(bare.parent().expect("mirror dir")).expect("mirror dir");
                let (src_s, bare_s) = (
                    src.to_string_lossy().into_owned(),
                    bare.to_string_lossy().into_owned(),
                );
                git(
                    work_dir,
                    vec![
                        "-c".to_string(),
                        "protocol.file.allow=always".to_string(),
                        "clone".to_string(),
                        "--bare".to_string(),
                        src_s,
                        bare_s,
                    ],
                )
                .await;
            }
            let clean = |s: String| s.trim().to_lowercase();
            (clean(a), clean(b), clean(c))
        }

        /// The mirror fallback is bound to the target's ref: a production
        /// rollback to a preview-only commit fails fast instead of
        /// building a SHA that was never on `main`'s history.
        #[tokio::test]
        async fn production_rollback_refuses_preview_only_commits() {
            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("refscope").await;
            let work = std::path::PathBuf::from(&harness.state.config.work_dir);
            let (_main_sha, feature_sha) = seed_mirror_with_branch(&work, &app.slug).await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, &feature_sha, TargetIntent::Rollback)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 0
                }
            );
            assert!(executor.walked.lock().unwrap().is_empty());
            let row = get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.status, TargetDeployStatus::Failed);
            let error = row.error.expect("a failed attempt names its cause");
            assert!(
                error.contains("the rollback target is unavailable"),
                "actionable cause, got: {error}"
            );
        }

        /// The same preview-only commit drives on its own preview target:
        /// the gate follows the target's ref, so a preview rollback to a
        /// SHA on the preview ref's history is served from the warm
        /// mirror.
        #[tokio::test]
        async fn preview_rollback_drives_from_its_own_ref_history() {
            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("ownref").await;
            let work = std::path::PathBuf::from(&harness.state.config.work_dir);
            let (_main_sha, feature_sha) = seed_mirror_with_branch(&work, &app.slug).await;
            let env = crate::db::create_environment(
                pool,
                &harness.state.config,
                crate::db::NewEnvironment {
                    app_id: &app.id,
                    slug: &app.slug,
                    label: "feature",
                    kind: crate::models::EnvironmentKind::Branch,
                    git_ref: "refs/heads/feature",
                    created_by: "local",
                    listen: 31222,
                    internal: 31223,
                },
            )
            .await
            .expect("preview environment");
            assert_eq!(env.git_ref, "refs/heads/feature");
            let target = ensure_preview_target(pool, &app.id, "refs/heads/feature")
                .await
                .expect("preview target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, &feature_sha, TargetIntent::Rollback)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 1
                }
            );
            assert_eq!(
                *executor.walked.lock().unwrap(),
                vec![(feature_sha.clone(), DeployTrigger::Rollback)]
            );
            let target = get_target(pool, &target.id)
                .await
                .expect("read")
                .expect("target");
            assert_eq!(target.serving_sha.as_deref(), Some(feature_sha.as_str()));
            assert_eq!(
                get_deployment(pool, &deployment_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Serving
            );
        }

        /// A preview ref drives while `main` is still unborn: the probe
        /// judges the target ref itself, not HEAD, so a dangling HEAD
        /// with a live preview ref still serves. A HEAD-only check would
        /// leave this row queued until the grace.
        #[tokio::test]
        async fn preview_drives_while_main_is_unborn() {
            use std::time::Duration;

            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("unbornmain").await;
            let work = std::path::PathBuf::from(&harness.state.config.work_dir);
            let (_main_sha, feature_sha) = seed_mirror_with_branch(&work, &app.slug).await;
            // Unborn main on the push mirror only: delete the ref and
            // point HEAD at it, the way a feature-only repo looks.
            let push = work.join("git-http").join(format!("{}.git", app.slug));
            let git_dir = format!("--git-dir={}", push.display());
            for args in [
                vec!["update-ref", "-d", "refs/heads/main"],
                vec!["symbolic-ref", "HEAD", "refs/heads/main"],
            ] {
                let mut refs = vec![git_dir.as_str()];
                refs.extend(args.iter().copied());
                crate::host::exec::run_cmd(
                    "git",
                    &refs,
                    None,
                    &[("GIT_CONFIG_NOSYSTEM", "1")],
                    Duration::from_secs(30),
                )
                .await
                .expect("reshape push mirror");
            }
            let env = crate::db::create_environment(
                pool,
                &harness.state.config,
                crate::db::NewEnvironment {
                    app_id: &app.id,
                    slug: &app.slug,
                    label: "feature",
                    kind: crate::models::EnvironmentKind::Branch,
                    git_ref: "refs/heads/feature",
                    created_by: "local",
                    listen: 31224,
                    internal: 31225,
                },
            )
            .await
            .expect("preview environment");
            assert_eq!(env.git_ref, "refs/heads/feature");
            let target = ensure_preview_target(pool, &app.id, "refs/heads/feature")
                .await
                .expect("preview target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, &feature_sha, TargetIntent::Deploy)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 1
                }
            );
            assert_eq!(
                get_deployment(pool, &deployment_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Serving
            );
        }

        /// Rolling forward between rollbacks drives: with `main` at C,
        /// roll back to B, then A, then B again. The deploy mirror's
        /// `main` tracks the last deploy (B, then A), so ancestry read
        /// there would fail the final roll-forward; ancestry against the
        /// push mirror's real refs keeps it drivable.
        #[tokio::test]
        async fn rollback_forward_between_rollbacks_drives() {
            use std::time::Duration;

            async fn move_deploy_main(work_dir: &std::path::Path, slug: &str, sha: &str) {
                let bare = work_dir.join("repos").join(format!("{slug}.git"));
                crate::host::exec::run_cmd(
                    "git",
                    &[
                        &format!("--git-dir={}", bare.display()),
                        "update-ref",
                        "refs/heads/main",
                        sha,
                    ],
                    None,
                    &[],
                    Duration::from_secs(30),
                )
                .await
                .expect("move deploy main");
            }
            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("rollforward").await;
            let work = std::path::PathBuf::from(&harness.state.config.work_dir);
            let (a, b, c) = seed_linear_mirror(&work, &app.slug).await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let executor = Arc::new(FakeExecutor::default());
            for (sha, intent) in [
                (c.as_str(), TargetIntent::Deploy),
                (b.as_str(), TargetIntent::Rollback),
                (a.as_str(), TargetIntent::Rollback),
                (b.as_str(), TargetIntent::Rollback),
            ] {
                let AdvanceOutcome::Advanced { .. } =
                    advance_desired(pool, &target.id, sha, intent)
                        .await
                        .expect("advance")
                else {
                    panic!("must allocate");
                };
                let report = drive_ready_targets_with(
                    pool,
                    &harness.state.config,
                    &harness.state.wal,
                    &harness.state.procs,
                    &harness.state.logs,
                    &harness.state.deploying,
                    executor.clone(),
                )
                .await;
                assert_eq!(
                    report,
                    DriveReport {
                        checked: 1,
                        driven: 1
                    },
                    "rollback to {sha} must drive"
                );
                // `materialize_bundle` force-moves the deploy mirror's ref
                // to whatever just deployed — never the push mirror's.
                move_deploy_main(&work, &app.slug, sha).await;
            }
            assert_eq!(
                *executor.walked.lock().unwrap(),
                vec![
                    (c.clone(), DeployTrigger::Explicit),
                    (b.clone(), DeployTrigger::Rollback),
                    (a.clone(), DeployTrigger::Rollback),
                    (b.clone(), DeployTrigger::Rollback),
                ]
            );
            let target = get_target(pool, &target.id)
                .await
                .expect("read")
                .expect("target");
            assert_eq!(target.serving_sha.as_deref(), Some(b.as_str()));
        }

        /// A wiped push mirror never fails a rollback: with no resolvable
        /// HEAD the probe cannot judge history, so the row stays queued
        /// with no error. Once the mirror is rebuilt the next tick drives
        /// it — the disaster-recovery shape (wipe/restore), where operators
        /// roll back before any git request re-touches the slug.
        #[tokio::test]
        async fn rollback_waits_out_a_cold_push_mirror() {
            use std::time::Duration;

            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("coldmirror").await;
            let work = std::path::PathBuf::from(&harness.state.config.work_dir);
            let (_a, b, _c) = seed_linear_mirror(&work, &app.slug).await;
            // Post-wipe state: the push mirror is gone and the stub store
            // holds no manifest, so the sync rebuilds nothing.
            std::fs::remove_dir_all(work.join("git-http").join(format!("{}.git", app.slug)))
                .expect("wipe push mirror");
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, &b, TargetIntent::Rollback)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            let executor = Arc::new(FakeExecutor::default());
            let tick = |executor: Arc<FakeExecutor>| {
                drive_ready_targets_with(
                    pool,
                    &harness.state.config,
                    &harness.state.wal,
                    &harness.state.procs,
                    &harness.state.logs,
                    &harness.state.deploying,
                    executor,
                )
            };
            let report = tick(executor.clone()).await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 0
                }
            );
            assert!(executor.walked.lock().unwrap().is_empty());
            let row = get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.status, TargetDeployStatus::Queued);
            assert_eq!(row.error, None);
            // The mirror rebuilt (what the sync restores from the store):
            // clear the empty shell the cold sync left behind, then lay
            // the real refs. The next tick drives the rollback.
            let src = work.join(format!("{}-linear-src", app.slug));
            let bare = work.join("git-http").join(format!("{}.git", app.slug));
            std::fs::remove_dir_all(&bare).ok();
            std::fs::create_dir_all(bare.parent().expect("mirror dir")).expect("mirror dir");
            crate::host::exec::run_cmd(
                "git",
                &[
                    "clone",
                    "--bare",
                    &src.to_string_lossy(),
                    &bare.to_string_lossy(),
                ],
                None,
                &[("GIT_CONFIG_NOSYSTEM", "1")],
                Duration::from_secs(30),
            )
            .await
            .expect("rebuild push mirror");
            let report = tick(executor.clone()).await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 1
                }
            );
            assert_eq!(
                get_deployment(pool, &deployment_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Serving
            );
        }

        /// A row already adopted to `Building` is left to its owner: the
        /// driver never reaches the gate for non-queued rows, so the tick
        /// leaves the adopted attempt untouched. The gate-to-close
        /// interleave itself (an adoption landing between the gate and
        /// `fail_if_queued`) is covered at the store level by
        /// `fail_if_queued_only_closes_still_queued_rows` — the gate
        /// offers no deterministic hook to land an adoption mid-flight
        /// without test-only production plumbing.
        #[tokio::test]
        async fn adopted_building_rows_are_left_to_their_owner() {
            let (harness, _) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("adopted").await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, SHA_A, TargetIntent::Rollback)
                    .await
                    .expect("advance")
            else {
                panic!("must allocate");
            };
            // A concurrent explicit run coalesces onto the queued row and
            // adopts it, exactly like a legacy branch deploy racing the
            // driver tick.
            assert!(matches!(
                crate::host::target_fence::enter(
                    pool,
                    &app,
                    &DeployTarget::Production,
                    SHA_A,
                    DeployTrigger::Explicit,
                )
                .await
                .expect("fence enter"),
                crate::host::target_fence::FenceEnter::Proceed(_)
            ));
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 0,
                    driven: 0
                }
            );
            assert!(executor.walked.lock().unwrap().is_empty());
            let row = get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.status, TargetDeployStatus::Building);
            assert_eq!(row.error, None);
        }

        /// A rollback attempt keeps its intent into the pipeline: the driver
        /// claims the production lane for operator authority, and the pin
        /// the rollback recorded beforehand is untouched by the drive.
        #[tokio::test]
        async fn rollback_attempt_claims_the_production_lane() {
            use crate::deployment_target::record_pin;
            use crate::deployment_target::status::PinReason;

            let (harness, objects) = driver_harness().await;
            let pool = &harness.state.pool;
            let app = harness.seed_app("rollback").await;
            let target = ensure_production_target(pool, &app.id)
                .await
                .expect("target");
            record_pin(pool, &target.id, PinReason::Rollback, SHA_A)
                .await
                .expect("pin the rejected tip");
            let AdvanceOutcome::Advanced { deployment_id, .. } =
                advance_desired(pool, &target.id, SHA_B, TargetIntent::Rollback)
                    .await
                    .expect("advance rollback")
            else {
                panic!("must allocate");
            };
            objects.lock().unwrap().insert(
                bundle_key(&app.slug, "refs/heads/main", SHA_B),
                "bundle-bytes".to_string(),
            );
            let executor = Arc::new(FakeExecutor::default());
            let report = drive_ready_targets_with(
                pool,
                &harness.state.config,
                &harness.state.wal,
                &harness.state.procs,
                &harness.state.logs,
                &harness.state.deploying,
                executor.clone(),
            )
            .await;
            assert_eq!(
                report,
                DriveReport {
                    checked: 1,
                    driven: 1
                }
            );
            assert_eq!(
                *executor.walked.lock().unwrap(),
                vec![(SHA_B.to_string(), DeployTrigger::Rollback)]
            );
            // The pin survives the drive: reconciliation still cannot redeploy
            // the rejected tip while the rollback serves.
            let target = get_target(pool, &target.id)
                .await
                .expect("read")
                .expect("target");
            assert_eq!(target.pinned_sha.as_deref(), Some(SHA_A));
            assert_eq!(target.serving_sha.as_deref(), Some(SHA_B));
            assert_eq!(
                get_deployment(pool, &deployment_id)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Serving
            );
        }
    }
    /// The preview auto-seed runs once per fresh preview database: a stamped
    /// environment skips it (even with a fixed-PK seed file present and a
    /// cello binary that could never run), while a fresh row still discovers
    /// a missing seed file — and an unapplied seed leaves no stamp.
    #[tokio::test]
    async fn preview_seed_runs_once_per_environment_row() {
        let dir = std::env::temp_dir().join(format!("noite-seed-once-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        let pool = crate::db::connect(&url).await.expect("connect");
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "seed-app",
                slug: "seed-app",
                user_id: "local",
                subdomain: "seed-app.localhost",
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app");
        let src = dir.join("src");
        let root = dir.join("root");
        std::fs::create_dir_all(&src).expect("src");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(
            src.join("noite.seed.sql"),
            "INSERT INTO notes (id, body) VALUES (1, 'seed');",
        )
        .expect("seed file");
        let cello = crate::host::void_cohost::CelloDeploy {
            cello_bin: "cello-test-no-such-binary",
            env: &[],
            bucket: "test-bucket",
            endpoint: "http://localhost:9000",
            region: "test",
            timeout: std::time::Duration::from_secs(5),
            sourcemap: None,
        };
        async fn run_seed(
            pool: &sqlx::SqlitePool,
            cfg: &crate::config::Config,
            cello: &crate::host::void_cohost::CelloDeploy<'_>,
            root: &std::path::Path,
            src: &std::path::Path,
            env: &crate::models::Environment,
        ) -> String {
            let target = DeployTarget::Environment(Box::new(env.clone()));
            let mut progress = Progress {
                pool,
                app_id: env.app_id.as_str(),
                cancel: None,
                environment_id: Some(env.id.clone()),
                sha: Some("abc123".to_string()),
                id: None,
                step: "migrate",
            };
            seed_preview_after_migrate(cfg, cello, "scope", root, src, &target, &mut progress)
                .await
                .expect("seed");
            progress.id.clone().expect("deploy row")
        }
        // A stamped environment skips before the seed file, the bindings, or
        // cello are ever touched.
        let stamped = crate::db::create_environment(
            &pool,
            &cfg,
            crate::db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "stamped",
                kind: crate::models::EnvironmentKind::Branch,
                git_ref: "refs/heads/stamped",
                created_by: "test",
                listen: 30010,
                internal: 30011,
            },
        )
        .await
        .expect("stamped env");
        crate::db::environments::mark_environment_seeded(&pool, &stamped.id)
            .await
            .expect("stamp");
        let row_id = run_seed(&pool, &cfg, &cello, &root, &src, &stamped).await;
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(&row_id)
            .fetch_one(&pool)
            .await
            .expect("log");
        assert!(log.contains("already applied"), "redeploys skip: {log}");
        // A fresh row with no seed file discovers it quietly and stamps
        // nothing; a fresh row with a seed file but no D1 bindings applies
        // nothing and stamps nothing either.
        let _ = std::fs::remove_file(src.join("noite.seed.sql"));
        let fresh = crate::db::create_environment(
            &pool,
            &cfg,
            crate::db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "fresh",
                kind: crate::models::EnvironmentKind::Branch,
                git_ref: "refs/heads/fresh",
                created_by: "test",
                listen: 30012,
                internal: 30013,
            },
        )
        .await
        .expect("fresh env");
        let row_id = run_seed(&pool, &cfg, &cello, &root, &src, &fresh).await;
        let log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(&row_id)
            .fetch_one(&pool)
            .await
            .expect("log");
        assert!(log.contains("no noite.seed.sql"), "missing seed: {log}");
        assert_eq!(
            crate::db::get_environment(&pool, &fresh.id)
                .await
                .expect("read back")
                .expect("row")
                .seeded_at,
            None,
            "no seed file, no stamp"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A runner restart after staged migrations completed (target row in
    /// `Migrating`) is recovered on boot as a failed, retryable deploy: the
    /// target attempt and its linked legacy deploy row close immediately,
    /// the app chip says failed, the Void event stream gets its terminal
    /// error event, and the same SHA can advance a fresh attempt whose
    /// migration step is skipped because this tree already migrated.
    #[tokio::test]
    async fn restart_after_migrations_before_activation_recovers_failed_and_retryable() {
        use crate::deployment_target::{
            advance_desired, ensure_production_target, get_deployment, record_attempt_deploy_id,
            record_migration_done, transition, AdvanceOutcome, TargetDeployStatus, TargetIntent,
            TransitionOutcome,
        };
        let harness = crate::api::tests::Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = harness.seed_app("restartrec").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } = advance_desired(pool, &target.id, sha, TargetIntent::Deploy)
            .await
            .expect("advance")
        else {
            panic!("first advance must allocate");
        };
        // The pipeline created its legacy deploy row, linked it, and walked
        // the target through the staged migrate to `Migrating`.
        let deploy = crate::db::upsert_deploy(
            pool,
            None,
            &app.id,
            None,
            crate::models::DeployStatus::Deploying,
            Some(sha),
            "▸ migrate: D1 migrations via the staged worker\n",
        )
        .await
        .expect("deploy row");
        assert!(
            record_attempt_deploy_id(pool, &target.id, &deployment_id, generation, &deploy.id)
                .await
                .expect("link")
        );
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
        ] {
            assert_eq!(
                transition(pool, &target.id, &deployment_id, generation, next, None)
                    .await
                    .expect("stage"),
                TransitionOutcome::Applied,
                "{next:?}"
            );
        }
        // The staged migration completed, the deploy is a Void upload stream.
        record_migration_done(pool, &app.id, None, sha, &deploy.id)
            .await
            .expect("record migration");
        sqlx::query(
            "INSERT INTO void_deploy_event (deployment_id, seq, event_json) VALUES (?, 1, ?)",
        )
        .bind(&deployment_id)
        .bind(r#"{"event":"start"}"#)
        .execute(pool)
        .await
        .expect("event");
        // A restart: the in-memory run is gone (no cancel token) and the row
        // is older than the boot sweep's zero budget.
        sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&deployment_id)
            .execute(pool)
            .await
            .expect("backdate");
        let closed = crate::deployment_target::sweep_orphaned_attempts(pool, 0, None, &|_| false)
            .await
            .expect("sweep");
        assert_eq!(closed.len(), 1);
        super::recover_orphaned_deployments(pool, &closed).await;

        let attempt = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("attempt");
        assert_eq!(attempt.status, TargetDeployStatus::Failed);
        let detail = attempt.error.clone().expect("orphan detail");
        assert!(detail.contains("orphaned attempt"), "{detail}");

        let v1 = crate::db::get_deploy(pool, &app.id, &deploy.id)
            .await
            .expect("read v1")
            .expect("v1 row");
        assert_eq!(v1.status, crate::models::DeployStatus::Failed);
        assert!(v1
            .error
            .as_deref()
            .unwrap_or("")
            .contains("orphaned attempt"));
        assert!(v1.log.contains("ERROR: orphaned attempt"), "{}", v1.log);
        assert_eq!(
            crate::db::get_app(pool, &app.id)
                .await
                .expect("read app")
                .expect("app")
                .status,
            crate::models::AppStatus::Failed
        );

        let events: Vec<(String,)> = sqlx::query_as(
            "SELECT event_json FROM void_deploy_event WHERE deployment_id = ? ORDER BY seq",
        )
        .bind(&deployment_id)
        .fetch_all(pool)
        .await
        .expect("events");
        let last: serde_json::Value =
            serde_json::from_str(&events.last().expect("terminal event").0).expect("json");
        assert_eq!(last["event"], "error", "{last}");
        assert_eq!(last["message"], detail.as_str(), "{last}");

        // The migration marker survives the restart; a retry of the same SHA
        // allocates a fresh queued attempt.
        assert!(
            crate::deployment_target::migration_done(pool, &app.id, None, sha)
                .await
                .expect("marker")
        );
        let AdvanceOutcome::Advanced {
            generation: retry_generation,
            deployment_id: retry_id,
        } = advance_desired(pool, &target.id, sha, TargetIntent::Deploy)
            .await
            .expect("retry advance")
        else {
            panic!("a failed attempt must be retryable for the same SHA");
        };
        assert!(retry_generation > generation);
        assert_ne!(retry_id, deployment_id);
        assert_eq!(
            get_deployment(pool, &retry_id)
                .await
                .expect("read")
                .expect("retry")
                .status,
            TargetDeployStatus::Queued
        );
    }

    /// A crash after sweep_orphaned_attempts committed but before the
    /// follow-up cleanup ran must not strand the deploy: the next boot
    /// reselects the sweep-failed attempt and finishes the same guarded
    /// cleanup, and repeating recovery changes nothing.
    #[tokio::test]
    async fn boot_recovery_resumes_after_crash_between_sweep_and_cleanup() {
        use crate::deployment_target::{
            advance_desired, ensure_production_target, get_deployment, record_attempt_deploy_id,
            transition, AdvanceOutcome, TargetDeployStatus, TargetIntent, TransitionOutcome,
        };
        let harness = crate::api::tests::Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = harness.seed_app("restartcrash").await;
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } = advance_desired(pool, &target.id, sha, TargetIntent::Deploy)
            .await
            .expect("advance")
        else {
            panic!("first advance must allocate");
        };
        let deploy = crate::db::upsert_deploy(
            pool,
            None,
            &app.id,
            None,
            crate::models::DeployStatus::Deploying,
            Some(sha),
            "▸ migrate: D1 migrations via the staged worker\n",
        )
        .await
        .expect("deploy row");
        assert!(
            record_attempt_deploy_id(pool, &target.id, &deployment_id, generation, &deploy.id)
                .await
                .expect("link")
        );
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
        ] {
            assert_eq!(
                transition(pool, &target.id, &deployment_id, generation, next, None)
                    .await
                    .expect("stage"),
                TransitionOutcome::Applied,
                "{next:?}"
            );
        }
        sqlx::query(
            "INSERT INTO void_deploy_event (deployment_id, seq, event_json) VALUES (?, 1, ?)",
        )
        .bind(&deployment_id)
        .bind(r#"{"event":"start"}"#)
        .execute(pool)
        .await
        .expect("event");
        sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&deployment_id)
            .execute(pool)
            .await
            .expect("backdate");

        // Boot 1: the sweep commits the failed attempt, then the runner
        // crashes before the linked-row/event cleanup runs.
        let closed = crate::deployment_target::sweep_orphaned_attempts(pool, 0, None, &|_| false)
            .await
            .expect("sweep");
        assert_eq!(closed.len(), 1);
        assert_eq!(
            get_deployment(pool, &deployment_id)
                .await
                .expect("read")
                .expect("attempt")
                .status,
            TargetDeployStatus::Failed
        );
        let still_open = crate::db::get_deploy(pool, &app.id, &deploy.id)
            .await
            .expect("read v1")
            .expect("v1 row");
        assert_eq!(
            still_open.status,
            crate::models::DeployStatus::Deploying,
            "the crash left the linked row in flight"
        );
        let events: Vec<(String,)> = sqlx::query_as(
            "SELECT event_json FROM void_deploy_event WHERE deployment_id = ? ORDER BY seq",
        )
        .bind(&deployment_id)
        .fetch_all(pool)
        .await
        .expect("events");
        assert_eq!(events.len(), 1, "no terminal event yet");

        // Boot 2: the sweep skips the already-failed row; recovery reselects
        // it by the orphan prefix and finishes the cleanup.
        let next_sweep =
            crate::deployment_target::sweep_orphaned_attempts(pool, 0, None, &|_| false)
                .await
                .expect("second sweep");
        assert!(next_sweep.is_empty());
        super::recover_orphaned_deployments(pool, &next_sweep).await;

        let attempt = get_deployment(pool, &deployment_id)
            .await
            .expect("read")
            .expect("attempt");
        let detail = attempt.error.clone().expect("orphan detail");
        let v1 = crate::db::get_deploy(pool, &app.id, &deploy.id)
            .await
            .expect("read v1")
            .expect("v1 row");
        assert_eq!(v1.status, crate::models::DeployStatus::Failed);
        assert!(v1.log.contains("ERROR: orphaned attempt"), "{}", v1.log);
        assert_eq!(
            crate::db::get_app(pool, &app.id)
                .await
                .expect("read app")
                .expect("app")
                .status,
            crate::models::AppStatus::Failed
        );
        let events: Vec<(String,)> = sqlx::query_as(
            "SELECT event_json FROM void_deploy_event WHERE deployment_id = ? ORDER BY seq",
        )
        .bind(&deployment_id)
        .fetch_all(pool)
        .await
        .expect("events");
        assert_eq!(events.len(), 2, "{events:?}");
        let last: serde_json::Value =
            serde_json::from_str(&events[1].0).expect("terminal event json");
        assert_eq!(last["event"], "error", "{last}");
        assert_eq!(last["message"], detail.as_str(), "{last}");

        // Repeating recovery on the next boot is a no-op: no duplicate log
        // line or terminal event.
        let empty = crate::deployment_target::sweep_orphaned_attempts(pool, 0, None, &|_| false)
            .await
            .expect("third sweep");
        super::recover_orphaned_deployments(pool, &empty).await;
        let v1_again = crate::db::get_deploy(pool, &app.id, &deploy.id)
            .await
            .expect("read v1")
            .expect("v1 row");
        assert_eq!(
            v1_again.log.matches("ERROR: orphaned attempt").count(),
            1,
            "{}",
            v1_again.log
        );
        let event_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM void_deploy_event WHERE deployment_id = ?")
                .bind(&deployment_id)
                .fetch_one(pool)
                .await
                .expect("event count");
        assert_eq!(event_count, 2, "no duplicate terminal event");
    }

    /// The migration guard skips re-invoking the migration endpoints when a
    /// retry re-advances the same deploy tree, while a different SHA still
    /// runs the protocol.
    #[tokio::test]
    async fn staged_migrate_skips_when_the_tree_already_migrated() {
        let seam = StagedSeam::spawn("migskip").await;
        crate::deployment_target::store::apply_schema(&seam.pool)
            .await
            .expect("targets schema");
        seam.write_capabilities();
        seam.write_invoke(
            "invoke-app",
            200,
            r#"{"ok":true,"migrations":[{"name":"0001.sql","applied":true}]}"#,
        );
        seam.write_invoke("invoke-auth", 200, r#"{"ok":true}"#);
        let (log, dir) = seam.fake_env();
        let env = vec![
            ("FAKE_CELLO_LOG", log.as_str()),
            ("FAKE_CELLO_DIR", dir.as_str()),
        ];
        let cello = seam.cello(&env);
        let target = DeployTarget::Production;
        let app_side = crate::host::void_cohost::FleetApp {
            dir: seam.root.path(),
            cwd: None,
            timeout: std::time::Duration::from_secs(30),
            sourcemap: None,
            read_root: None,
        };
        let staged = crate::host::void_cohost::stage_fleet_in_order(
            &seam.pool,
            &seam.app.id,
            None,
            &cello,
            &[],
            &app_side,
        )
        .await
        .expect("stage");
        let app_calls = |calls: &[String]| {
            calls
                .iter()
                .filter(|call| call.contains("--path /__void/migrate/app "))
                .count()
        };
        let mut first = Progress {
            pool: &seam.pool,
            app_id: &seam.app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "migrate",
        };
        migrate_void_app_staged(
            MigrateInputs {
                pool: &seam.pool,
                cfg: &seam.cfg,
                app: &seam.app,
                target: &target,
                src_dir: seam.src.path(),
                deploy_root: seam.root.path(),
                commit_sha: "abc123",
                progress: &mut first,
            },
            &cello,
            &staged,
        )
        .await
        .expect("first migrate");
        assert_eq!(app_calls(&seam.invocations()), 1);

        // The runner restarted and a retry re-runs the same SHA: no
        // migration endpoint is invoked again.
        let mut retry = Progress {
            pool: &seam.pool,
            app_id: &seam.app.id,
            cancel: None,
            environment_id: None,
            sha: Some("abc123".to_string()),
            id: None,
            step: "migrate",
        };
        migrate_void_app_staged(
            MigrateInputs {
                pool: &seam.pool,
                cfg: &seam.cfg,
                app: &seam.app,
                target: &target,
                src_dir: seam.src.path(),
                deploy_root: seam.root.path(),
                commit_sha: "abc123",
                progress: &mut retry,
            },
            &cello,
            &staged,
        )
        .await
        .expect("retry migrate skips");
        assert_eq!(
            app_calls(&seam.invocations()),
            1,
            "the same tree never migrates twice"
        );
        let retry_log: String = sqlx::query_scalar("SELECT log FROM deploy WHERE id = ?")
            .bind(retry.id.clone().expect("retry deploy row"))
            .fetch_one(&seam.pool)
            .await
            .expect("log");
        assert!(retry_log.contains("already applied"), "{retry_log}");

        // A different SHA is a different deploy tree and runs migrations.
        let mut other = Progress {
            pool: &seam.pool,
            app_id: &seam.app.id,
            cancel: None,
            environment_id: None,
            sha: Some("def456".to_string()),
            id: None,
            step: "migrate",
        };
        migrate_void_app_staged(
            MigrateInputs {
                pool: &seam.pool,
                cfg: &seam.cfg,
                app: &seam.app,
                target: &target,
                src_dir: seam.src.path(),
                deploy_root: seam.root.path(),
                commit_sha: "def456",
                progress: &mut other,
            },
            &cello,
            &staged,
        )
        .await
        .expect("different sha migrates");
        assert_eq!(app_calls(&seam.invocations()), 2);
    }
}
