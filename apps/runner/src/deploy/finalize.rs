//! Finalize and reload: pre-migration snapshots, fleet health, guarded publish, and outcome logging.

use super::*;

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
pub(crate) async fn migrating_d1_databases(deploy_root: &Path) -> anyhow::Result<Vec<String>> {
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
pub(crate) async fn export_d1_database(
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
pub(crate) async fn d1_database_exists(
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
pub(crate) struct SnapshotInputs<'a, 'b, 'c> {
    pub(crate) cfg: &'a Config,
    pub(crate) scope_key: &'a str,
    pub(crate) app: &'a App,
    pub(crate) target: &'a DeployTarget,
    pub(crate) deploy_id: &'a str,
    pub(crate) deploy_root: &'a Path,
    pub(crate) src_dir: &'a Path,
    pub(crate) progress: &'b mut Progress<'c>,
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
pub(crate) async fn snapshot_production_d1_before_migrate(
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
pub(crate) fn pre_migration_snapshot_dirs_to_prune(
    listing: &str,
    prefix: &str,
    keep: usize,
) -> Vec<String> {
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
pub(crate) async fn ensure_prior_fleet_healthy(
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
    if !crate::fleet::sleep::wait_healthy(cfg, port, budget).await {
        anyhow::bail!("prior fleet not healthy within {}s", cfg.wake_timeout_s);
    }
    Ok(())
}

/// The worker's warnings in one log write: the first 20 plus a count. One
/// write, not one per warning — warnings are tenant-controlled, and every
/// write is ~3 sqlite queries on the writer every app's deploys share.
pub(crate) async fn log_migrate_warnings(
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
pub(crate) async fn log_migrate_outcome(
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
pub(crate) fn quoted(names: &[&str]) -> String {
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
pub(crate) async fn publish_guarded_route(
    pool: &SqlitePool,
    cfg: &Config,
    app: &App,
    target: &DeployTarget,
    sha: &str,
    fence: &crate::edge::target_fence::TargetFence,
) -> anyhow::Result<()> {
    use crate::edge::edge_table::{CommittedPublish, MarkLive, Pushed};
    crate::edge::edge_table::release_target(&held_target_for(app, target));
    match crate::edge::edge_table::publish_committed_target(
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
