//! Migration deliveries: staged D1 protocol, tenant migrations, and the migration lock.

use super::*;

/// Everything the `migrate` step borrows, grouped so each delivery stays a
/// plain function (eight loose parameters would need a lint exception,
/// which the repo does not add).
pub(crate) struct MigrateInputs<'a, 'b, 'c> {
    pub(crate) pool: &'a SqlitePool,
    pub(crate) cfg: &'a Config,
    pub(crate) app: &'a App,
    pub(crate) target: &'a DeployTarget,
    pub(crate) src_dir: &'a Path,
    pub(crate) deploy_root: &'a Path,
    pub(crate) commit_sha: &'a str,
    pub(crate) progress: &'b mut Progress<'c>,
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
pub(crate) async fn claim_migrating_stage(
    pool: &SqlitePool,
    fence: &crate::host::target_fence::TargetFence,
    progress: &mut Progress<'_>,
) -> anyhow::Result<()> {
    progress.commit_cancel()?;
    if !crate::host::target_fence::step(pool, fence, TargetDeployStatus::Staging).await? {
        anyhow::bail!("deploy superseded: a newer generation won the target; not migrating");
    }
    if !crate::host::target_fence::step(pool, fence, TargetDeployStatus::Migrating).await? {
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
pub(crate) struct LockRecoverCtx<'a> {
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
pub(crate) fn migration_holder_id_valid(id: &str) -> bool {
    id.len() > "migatt_".len()
        && id.starts_with("migatt_")
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A lock older than the stale budget is no live run's: a live migrate caps
/// at the 300 s worker execution plus retries, so 30 minutes is far past
/// any run that could still be driving it. Unparsable timestamps fail
/// closed toward keeping the lock.
pub(crate) fn migration_lock_stale(acquired_at: &str, now_ms: i64) -> bool {
    let Ok(acquired) = chrono::DateTime::parse_from_rfc3339(acquired_at) else {
        return false;
    };
    now_ms.saturating_sub(acquired.timestamp_millis())
        > DEAD_MIGRATION_LOCK_STALE_SECS.saturating_mul(1000)
}

/// The full reclaim rule: a known runner-driven attempt, a closed deployment
/// with no live token, the lock row still naming it, and a stale lock.
pub(crate) fn dead_lock_reclaimable(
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
pub(crate) async fn migration_deployment_closed(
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
pub(crate) fn d1_first_row(
    value: &serde_json::Value,
) -> Option<&serde_json::Map<String, serde_json::Value>> {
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
pub(crate) fn refuse_probe_miss(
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

pub(crate) async fn drive_migration_protocol(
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
pub(crate) async fn migrate_void_app_staged(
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
pub(crate) async fn probe_staged_generation(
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
pub(crate) async fn activate_after_staged_migrate(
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
pub(crate) async fn migrate_void_app(inputs: MigrateInputs<'_, '_, '_>) -> anyhow::Result<()> {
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
pub(crate) async fn migrate_tenant_d1(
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
