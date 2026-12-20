//! Deploy pipeline: one closed state machine (see `docs/agents/state-machines.md`)
//! with a single transition point (`prepare_attempt` claiming `queued → building`
//! through the generation fence). Stage modules below own one pipeline seam
//! each; this file keeps the public entry points and the orchestration
//! (`deploy_app`, `deploy_tip`, `run_pipeline`, `run_entered`, the target driver).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;

use self::cancel::CANCELLED;
use crate::config::Config;
use crate::credentials;
use crate::db;
use crate::deployment_target::{
    fail_if_queued, get_deployment, get_target, queued_attempts, record_attempt_deploy_id,
    supersede_claim, transition, FailQueuedOutcome, TargetDeployStatus, TargetDeployment,
    TargetIntent, TargetKind, TransitionOutcome,
};
use crate::host::exec::{self, Sandbox};

use crate::git::git_store::GitWal;
use crate::telemetry::logs::LogState;

use crate::host::s3;

use self::lifecycle::sha_same;
use crate::data::tenant_d1;
use crate::data::void_cohost;
use crate::data::void_migrate;
use crate::fleet::supervisor::{self, ProcMap};
use crate::git::tips::TipBundle;
use crate::models::{App, DeployStatus, Environment};
use crate::sandbox::void_sandbox;
use crate::void::void_deploy;
use crate::void::void_proxy;
use sqlx::SqlitePool;

pub mod build;
pub mod claims;
pub mod environments;
pub mod fetch;
pub mod finalize;
pub mod migrate;
pub mod release;
pub mod rollback;
#[cfg(test)]
mod tests;

pub(crate) use self::build::*;
pub(crate) use self::claims::*;
pub(crate) use self::environments::*;
pub(crate) use self::fetch::*;
pub(crate) use self::finalize::*;
pub(crate) use self::migrate::*;
pub(crate) use self::release::*;
pub(crate) use self::rollback::*;
/// Cadence of the target-deployment driver: prompt enough that a queued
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

/// The target-deployment driver (stack spec §3.2): queued `target_deployment`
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
    fence: crate::edge::target_fence::TargetFence,
    /// The v1 row pre-created at claim time and linked to the attempt, so
    /// the pipeline continues this row instead of minting a second one.
    deploy_id: Option<String>,
    /// The stop token for the pre-created row, registered the moment the
    /// row exists: a stop between claim and pipeline start trips this, so
    /// the run ends in the cancel line instead of failing on a row the
    /// endpoint already closed.
    early_cancel: Option<crate::deploy::cancel::CancelHandle>,
    /// Holds the `early_cancel` registration until the run ends: dropping
    /// the attempt before the pipeline starts releases the token, so a
    /// later stop answers from the row instead of a stale key.
    release: Option<crate::deploy::cancel::ReleaseGuard>,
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
        .map(|id| crate::deploy::cancel::CANCELS.register(id));
    let release = deploy_id
        .as_deref()
        .map(|id| crate::deploy::cancel::CANCELS.guard(id));
    Ok(Some(PreparedAttempt {
        app,
        target,
        object_key,
        fetch_ref,
        sha: row.sha.clone(),
        trigger,
        claim,
        fence: crate::edge::target_fence::TargetFence {
            target_id: target_row.id.clone(),
            deployment_id: row.id.clone(),
            generation: row.generation,
        },
        deploy_id,
        early_cancel,
        release,
    }))
}

/// Why a deploy runs. A tip deploy is deduped against the sha already live
/// (the push fast-path and the reconcile poll can both fire for one push); an
/// explicit one (redeploy, branch deploy) always builds, so redeploying the
/// live sha rebuilds it. A rollback advances the target fence with the
/// rollback intent so the operator pin on the rejected tip survives the
/// rollback's own advance (see `crate::edge::target_fence`).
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
    let early_cancel = deploy_id.map(|id| crate::deploy::cancel::CANCELS.register(id));
    // Covers every early return below (a claim that times out or is
    // refused): the pre-created row keeps no live token once this run ends.
    let _early_release = deploy_id.map(|id| crate::deploy::cancel::CANCELS.guard(id));
    let claimed = match deploy_id {
        Some(_) => {
            let wait =
                Duration::from_millis(crate::deploy::lifecycle::DEPLOY_STUCK_MS.unsigned_abs());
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
/// (or adopt) through `target_fence::enter`; the driver adopts the exact
/// queued row it claimed, so a concurrent advance can never resurrect a
/// superseded SHA under it.
enum EnterMode {
    /// Advance the desired SHA (coalescing onto an in-flight row, refusing
    /// the pinned tip), exactly as before.
    Auto,
    /// Drive this already-claimed attempt: no advance, no coalesce, no
    /// second row — the stages run under the adopted fence.
    Adopted(crate::edge::target_fence::TargetFence),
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
/// explicit, rollback) and the target driver — one pipeline, decided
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
    early_cancel: Option<crate::deploy::cancel::CancelHandle>,
    _claim: AppClaim,
    enter: EnterMode,
) {
    // A deploy is activity (SPEC, Scale to zero): wake an asleep app — or
    // preview environment — so the reconcile loop spawns the fleet this
    // release lands in.
    match &target {
        DeployTarget::Production => crate::fleet::sleep::wake_for_deploy(pool, procs, &app).await,
        DeployTarget::Environment(env) => {
            crate::fleet::sleep::wake_environment_for_deploy(pool, procs, env).await;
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
                crate::edge::target_fence::enter(pool, &app, &target, &commit_sha, trigger).await;
            let entered = match entered {
                Ok(entered) => entered,
                Err(e) => {
                    let e = anyhow::anyhow!("target fence enter failed: {e:#}");
                    record_pipeline_error(&app, &target, &mut progress, &e).await;
                    return;
                }
            };
            match entered {
                crate::edge::target_fence::FenceEnter::Proceed(fence) => {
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
                crate::edge::target_fence::FenceEnter::SkipSameSha => {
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
                crate::edge::target_fence::FenceEnter::RefusedPinned { pinned_sha } => {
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
            .map(|id| crate::deploy::cancel::CANCELS.register(id)),
    };
    // Released when this run ends, whatever id it actually used: a tip
    // deploy created its row above, so naming only the caller-supplied id
    // would leak one live token per background deploy for the life of the
    // process (and leave a stale, still-stoppable key behind).
    let _release = deploy_id
        .as_deref()
        .map(|id| crate::deploy::cancel::CANCELS.guard(id));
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
        Some(token) => crate::deploy::cancel::with(token.clone(), run).await,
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
pub(crate) struct Progress<'a> {
    pub(crate) pool: &'a SqlitePool,
    pub(crate) app_id: &'a str,
    /// The operator's stop button for this run; `None` only for a deploy the
    /// registry never saw (cannot happen: `deploy_app` registers before the
    /// pipeline starts).
    pub(crate) cancel: Option<crate::deploy::cancel::CancelHandle>,
    /// The environment this run targets; `None` is production. Decides which
    /// row the status lands on (the app, or the environment).
    pub(crate) environment_id: Option<String>,
    pub(crate) sha: Option<String>,
    pub(crate) id: Option<String>,
    pub(crate) step: &'static str,
}

impl Progress<'_> {
    /// Append a line under `status`. The row write refuses a move the
    /// transition table forbids: a run whose row another writer already
    /// closed (the stop endpoint, the stall sweep) stops here instead of
    /// rewriting a finished row.
    pub(crate) async fn log(&mut self, status: DeployStatus, text: &str) -> anyhow::Result<()> {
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
    pub(crate) async fn close(&mut self, status: DeployStatus, text: &str) -> anyhow::Result<()> {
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
    pub(crate) fn check_cancel(&self) -> anyhow::Result<()> {
        if self.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            anyhow::bail!("{CANCELLED}");
        }
        Ok(())
    }

    /// Enter the point of no return, atomically with the stop check: either
    /// this commits (and every later stop answers 409) or the operator's stop
    /// won and the run must not activate. That compare-and-swap is what makes
    /// a 200 answer mean "the activation will not happen".
    pub(crate) fn commit_cancel(&self) -> anyhow::Result<()> {
        match &self.cancel {
            Some(token) if !token.commit() => anyhow::bail!("{CANCELLED}"),
            _ => Ok(()),
        }
    }

    /// Enter `step`, logged as `▸ step: detail`.
    pub(crate) async fn step(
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
    pub(crate) async fn output(&mut self, out: &str) -> anyhow::Result<()> {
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
    pub(crate) async fn fail(&mut self, err: &anyhow::Error) -> anyhow::Result<()> {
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
        crate::deploy::auto_deploy::note_exhausted(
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
    fence: crate::edge::target_fence::TargetFence,
) -> anyhow::Result<()> {
    // Link this run's v1 row to the attempt it drives, so the API log read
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
            crate::deploy::cancel::CANCELS.alias(id, &fence.deployment_id);
            Some(crate::deploy::cancel::CANCELS.guard(&fence.deployment_id))
        }
        _ => {
            let _fresh = crate::deploy::cancel::CANCELS.register(&fence.deployment_id);
            Some(crate::deploy::cancel::CANCELS.guard(&fence.deployment_id))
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
    let mut build_check = crate::deploy::check_runs::start(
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
    let conclusion = crate::deploy::check_runs::conclusion_for_result(&result);
    build_check.finish(conclusion);
    if let Err(e) = &result {
        // Close the attempt row so it never wedges in-flight; a fence write
        // must never mask the pipeline error it reports.
        let cancelled = format!("{e:#}").contains(CANCELLED);
        crate::edge::target_fence::fail(pool, &fence, cancelled, &format!("{e:#}")).await;
    }
    result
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
    match crate::deploy::auto_deploy::for_target(pool, &app.id, target.environment_id()).await {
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
pub mod auto_deploy;
pub mod build_output;
pub mod builds;
pub mod cancel;
pub mod check_runs;
pub mod container_image;
pub mod fleet_env;
pub mod generated_config;
pub mod lifecycle;
pub mod oidc_identity;
pub mod package_manager;
pub mod source;
pub mod web_commit;
pub mod worker_vars;
