//! Rollback and retry: divert abort/restore, orphan recovery, and interrupted-divert boot repair.

use super::*;

/// One step of a diverted-deploy abort, in restore order. The order is the
/// contract: reactivate the old pins before reloading (so the reload runs
/// the restored generation), and release the route hold before pushing (so
/// the push republishes the restored route instead of another 503).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum DivertRestoreStep {
    ReactivateOldPins,
    ReloadFleet,
    ReleaseHold,
    PushRoutes,
}

/// The abort plan: the full restore when pins were captured (the activate
/// moved the pointer), or just unhold + push when nothing activated yet (a
/// capture or activate failure leaves the old generation serving).
pub(crate) fn divert_restore_plan(has_old_pins: bool) -> Vec<DivertRestoreStep> {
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
pub(crate) struct DivertAbort<'a, 'b> {
    pub(crate) pool: &'a SqlitePool,
    pub(crate) cfg: &'a Config,
    pub(crate) procs: &'a ProcMap,
    pub(crate) logs: &'a LogState,
    pub(crate) app: &'a App,
    pub(crate) target: &'a DeployTarget,
    pub(crate) cello: &'a void_cohost::CelloDeploy<'a>,
    pub(crate) old_pins: &'a Option<(Vec<(String, String)>, String)>,
    pub(crate) hold: &'a mut crate::host::edge_table::RouteHold,
    pub(crate) progress: &'a mut Progress<'b>,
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
pub(crate) fn abort_step_runs(reactivate_failed: bool, step: DivertRestoreStep) -> bool {
    !reactivate_failed || step == DivertRestoreStep::ReactivateOldPins
}
pub(crate) async fn abort_diverted_deploy(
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
pub(crate) async fn inherited_divert_pins(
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
pub(crate) fn activate_failure_restores_inherited_hold(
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
pub(crate) fn held_target_for(
    app: &App,
    target: &DeployTarget,
) -> crate::host::edge_table::HeldTarget {
    match target.environment() {
        Some(env) => crate::host::edge_table::HeldTarget::Env(env.id.clone()),
        None => crate::host::edge_table::HeldTarget::App(app.id.clone()),
    }
}
/// One persisted divert hold per held target: `app:<id>` for production,
/// `env:<id>` for a preview environment.
pub(crate) fn divert_hold_key(app: &App, target: &DeployTarget) -> String {
    match target.environment() {
        Some(env) => format!("env:{}", env.id),
        None => format!("app:{}", app.id),
    }
}

/// Delete the persisted hold row when the memory hold releases: a row
/// surviving to boot names the last good pins the sweep must reactivate.
/// Best-effort (the deploy already succeeded or already failed); a surviving
/// row is harmless — the boot sweep treats it as an interrupted divert.
pub(crate) async fn clear_divert_hold_row(pool: &SqlitePool, app: &App, target: &DeployTarget) {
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
pub(crate) async fn release_divert_hold(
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
