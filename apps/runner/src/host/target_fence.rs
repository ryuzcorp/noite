//! Generation-fenced Target/Deployment wiring for the live deploy pipeline
//! (stack spec §3.2, §9.2).
//!
//! The legacy deploy rows (`deploy` + `app.last_deploy_sha` /
//! `environment.last_deploy_sha`) keep their shape; this module adds the
//! Farol fence beside them: every pipeline run enters through [`enter`],
//! records each stage with [`step`], and flips the route only through
//! [`activate_for_route`], which refuses a stale generation instead of
//! publishing. A `Refused` outcome changes no committed state, so there is
//! nothing for the edge publisher to pick up — and only one deploy per app
//! holds the [`AppLock`] at a time, so a fence-approved
//! `deploy::publish_guarded_route` cannot interleave with another push for
//! the same target.
//!
//! Operator authority (§3.2): rollback/stop paths call
//! [`crate::deployment_target::record_pin`] before the pipeline advances;
//! [`enter`] with [`TargetIntent::Rollback`] never clears that pin (only a
//! newly observed upstream SHA or an explicit resume does), so reconcile
//! cannot redeploy the rejected tip while the rollback runs.

use sqlx::SqlitePool;

use crate::deployment_target::{
    advance_desired, ensure_preview_target, ensure_production_target, get_deployment,
    open_deployment, transition, try_activate, AdvanceOutcome, TargetDeployStatus, TargetIntent,
    TransitionOutcome,
};
use crate::host::deploy::{DeployTarget, DeployTrigger};
use crate::models::App;

/// One pipeline run's fence: the target row plus the attempt row this run
/// owns (or adopted when it coalesced onto an in-flight SHA).
#[derive(Debug, Clone)]
pub struct TargetFence {
    pub target_id: String,
    pub deployment_id: String,
    pub generation: i64,
}

/// What [`enter`] decided.
#[derive(Debug)]
pub enum FenceEnter {
    /// The run owns (or adopted) this attempt: record stages, activate at
    /// the route flip.
    Proceed(TargetFence),
    /// A duplicate observation with nothing new to do: return success
    /// without building (the in-flight run converges it).
    SkipSameSha,
    /// The SHA is the pinned (stopped/rolled-back) tip: refuse, reconcile
    /// retries after resume or a newer upstream SHA.
    RefusedPinned { pinned_sha: Option<String> },
}

/// Pipeline order rank for the in-flight stages. Terminal states are never
/// "at or past": a closed row aborts the run instead of recording over it.
fn stage_rank(status: TargetDeployStatus) -> Option<u8> {
    match status {
        TargetDeployStatus::Queued => Some(0),
        TargetDeployStatus::Building => Some(1),
        TargetDeployStatus::Checking => Some(2),
        TargetDeployStatus::Staging => Some(3),
        TargetDeployStatus::Migrating => Some(4),
        TargetDeployStatus::Activating => Some(5),
        _ => None,
    }
}

/// The fence's target row for one pipeline run, creating it on first deploy.
async fn ensure_fence_target(
    pool: &SqlitePool,
    app: &App,
    target: &DeployTarget,
) -> sqlx::Result<String> {
    // Belt and braces for test pools and boot races: the boot applies this
    // once, but an idempotent re-apply here can never hurt and keeps every
    // entry point fenced even if one forgot the boot step.
    crate::deployment_target::store::apply_schema(pool).await?;
    let row = match target {
        DeployTarget::Production => ensure_production_target(pool, &app.id).await?,
        DeployTarget::Environment(env) => {
            ensure_preview_target(pool, &app.id, &env.git_ref).await?
        }
    };
    Ok(row.id)
}

/// Enter the fence for one pipeline run: ensure the target row, advance the
/// desired SHA (coalescing duplicates, refusing the pinned tip), and record
/// `Building` on a fresh attempt.
pub async fn enter(
    pool: &SqlitePool,
    app: &App,
    target: &DeployTarget,
    sha: &str,
    trigger: DeployTrigger,
) -> sqlx::Result<FenceEnter> {
    let target_id = ensure_fence_target(pool, app, target).await?;
    let intent = match trigger {
        DeployTrigger::Tip | DeployTrigger::Explicit => TargetIntent::Deploy,
        DeployTrigger::Rollback => TargetIntent::Rollback,
    };
    match advance_desired(pool, &target_id, sha, intent).await? {
        AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } => {
            // Fresh attempt: mark it building. The activation gate is the
            // real fence; a refusal here only means the target moved on
            // between the two writes, and the stage hooks catch that too.
            let _ = transition(
                pool,
                &target_id,
                &deployment_id,
                generation,
                TargetDeployStatus::Building,
                None,
            )
            .await?;
            Ok(FenceEnter::Proceed(TargetFence {
                target_id,
                deployment_id,
                generation,
            }))
        }
        AdvanceOutcome::CoalescedSameSha { generation } => {
            // Same SHA already running: adopt its row instead of forking a
            // second attempt for one SHA. A background tip observes and
            // returns; an explicit run joins the in-flight attempt.
            if let Some(open) = open_deployment(pool, &target_id, generation).await? {
                if trigger == DeployTrigger::Tip {
                    return Ok(FenceEnter::SkipSameSha);
                }
                // Adopt the running row and mark it building if it has not
                // moved past there: without this a coalesced `Queued` row
                // would refuse the `Checking` hook below as out-of-order.
                match transition(
                    pool,
                    &target_id,
                    &open.id,
                    generation,
                    TargetDeployStatus::Building,
                    None,
                )
                .await?
                {
                    TransitionOutcome::Applied | TransitionOutcome::RefusedState { .. } => {}
                    TransitionOutcome::RefusedStale { .. } => {
                        return Ok(FenceEnter::SkipSameSha);
                    }
                }
                return Ok(FenceEnter::Proceed(TargetFence {
                    target_id,
                    deployment_id: open.id,
                    generation,
                }));
            }
            // The row closed between the advance and the read (stop, cancel,
            // failure): retry once for an explicit run so an operator action
            // is never silently dropped. A tip skips; the next tick retries.
            if trigger == DeployTrigger::Tip {
                return Ok(FenceEnter::SkipSameSha);
            }
            match advance_desired(pool, &target_id, sha, intent).await? {
                AdvanceOutcome::Advanced {
                    generation,
                    deployment_id,
                } => Ok(FenceEnter::Proceed(TargetFence {
                    target_id,
                    deployment_id,
                    generation,
                })),
                _ => Ok(FenceEnter::SkipSameSha),
            }
        }
        AdvanceOutcome::RefusedPinned { pinned_sha } => {
            Ok(FenceEnter::RefusedPinned { pinned_sha })
        }
        // Unreachable through the superseding entry point (only the upload
        // path refuses in-flight): converge like a coalesced run instead of
        // forking a second attempt for one target.
        AdvanceOutcome::RefusedInFlight { .. } => Ok(FenceEnter::SkipSameSha),
    }
}

/// Record one pipeline stage. Returns false when the run must stop before
/// doing more work: the target moved on (stale generation), the attempt row
/// closed underneath it, or an operator pin/stop revoked it. A coalesced
/// run whose adopted row already ran past this stage continues: only a
/// behind-or-closed row aborts.
pub async fn step(
    pool: &SqlitePool,
    fence: &TargetFence,
    next: TargetDeployStatus,
) -> sqlx::Result<bool> {
    match transition(
        pool,
        &fence.target_id,
        &fence.deployment_id,
        fence.generation,
        next,
        None,
    )
    .await?
    {
        TransitionOutcome::Applied => Ok(true),
        TransitionOutcome::RefusedStale { .. } => Ok(false),
        TransitionOutcome::RefusedState { .. } => {
            let current = get_deployment(pool, &fence.deployment_id).await?;
            Ok(matches!(current, Some(row) if {
                let rank = stage_rank(row.status);
                let want = stage_rank(next);
                matches!((rank, want), (Some(r), Some(w)) if r >= w) && row.status.is_in_flight()
            }))
        }
    }
}

/// Flip the route to this run's attempt: walk to `Activating` (the pipeline
/// just migrated), then [`try_activate`]. True means the serving pointer now
/// names this run's SHA and the caller may push the edge; false means a
/// newer generation won (or the row closed) and the caller must NOT route.
pub async fn activate_for_route(
    pool: &SqlitePool,
    fence: &TargetFence,
    activated_config_fingerprint: Option<&str>,
) -> sqlx::Result<bool> {
    if !step(pool, fence, TargetDeployStatus::Activating).await? {
        return Ok(false);
    }
    Ok(try_activate(
        pool,
        &fence.target_id,
        &fence.deployment_id,
        fence.generation,
        activated_config_fingerprint,
    )
    .await?
    .is_applied())
}

/// Close this run's attempt row after a failure. Best-effort: a fence write
/// must never mask the pipeline error it reports.
pub async fn fail(pool: &SqlitePool, fence: &TargetFence, cancelled: bool, detail: &str) {
    // A stop already closed this row: the endpoint wrote "Deployment was
    // canceled" as its story, and a later pipeline failure must not rewrite
    // it to failed (the row is the operator's receipt).
    if let Ok(Some(row)) = get_deployment(pool, &fence.deployment_id).await {
        if row.status == TargetDeployStatus::Cancelled {
            return;
        }
    }
    let next = if cancelled {
        TargetDeployStatus::Cancelled
    } else {
        TargetDeployStatus::Failed
    };
    let short = detail.chars().take(300).collect::<String>();
    let outcome = transition(
        pool,
        &fence.target_id,
        &fence.deployment_id,
        fence.generation,
        next,
        Some(&short),
    )
    .await;
    // `Cancelled` is refused out of `Activating` (a route flip may already
    // be in flight); a cancelled run that far along closes as failed so the
    // row never wedges in-flight. A stale generation needs nothing: the
    // winner owns the target now.
    match outcome {
        Ok(TransitionOutcome::Applied) | Ok(TransitionOutcome::RefusedStale { .. }) => {}
        _ => {
            let _ = transition(
                pool,
                &fence.target_id,
                &fence.deployment_id,
                fence.generation,
                TargetDeployStatus::Failed,
                Some(&short),
            )
            .await;
        }
    }
}
