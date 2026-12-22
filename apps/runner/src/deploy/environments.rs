//! Preview environments: auto-seed, staged-delivery decisions, and snapshot naming.

use super::*;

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
pub(crate) async fn seed_preview_after_migrate(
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
    let Some(seed) = crate::fleet::reconcile::preview_seed_sql(src_dir, None) else {
        progress
            .log(DeployStatus::Deploying, "seed: none (no noite.seed.sql)\n")
            .await?;
        return Ok(());
    };
    // Strict like every other tenant read: `seed` was pinned inside the
    // tree by `preview_seed_sql`, and its path below the canonical root
    // opens nothing in any component. A link anywhere below the root
    // refuses here instead of feeding outside bytes to the fleet.
    let root = src_dir
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("seed root unreadable: {e:#}"))?;
    let rel = seed
        .strip_prefix(&root)
        .map_err(|_| anyhow::anyhow!("seed file {} escapes the project", seed.display()))?;
    let rel = rel
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("seed file {} is not valid UTF-8", seed.display()))?;
    let sql =
        match crate::deploy::tenant_read::read_tenant_bytes(&root, rel, PREVIEW_SEED_MAX_BYTES) {
            Ok(bytes) => bytes,
            Err(crate::deploy::tenant_read::TenantReadError::TooLarge { .. }) => {
                anyhow::bail!(
                    "seed file {} is over the limit ({PREVIEW_SEED_MAX_BYTES}): split the fixture",
                    seed.display()
                );
            }
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "seed file {} unreadable: {e}",
                    seed.display()
                ));
            }
        };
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
pub(crate) async fn has_pending_void_migrations(src_dir: &Path) -> anyhow::Result<bool> {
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
pub(crate) async fn has_pending_tenant_migrations(deploy_root: &Path) -> anyhow::Result<bool> {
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
pub(crate) async fn refuse_staged_unavailable(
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
pub(crate) fn plan_snapshot_bindings(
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
pub(crate) enum StagedDelivery {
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
pub(crate) fn decide_staged_delivery(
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
pub(crate) fn parse_serving_pins(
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
pub(crate) async fn capture_serving_pins(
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
