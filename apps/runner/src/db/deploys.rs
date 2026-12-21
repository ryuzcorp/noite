//! Deploy history and the deploy/app status transitions it drives.
//!
//! A deploy targets production (`environment_id IS NULL`) or one preview
//! environment. The two never share state: a production deploy writes
//! `app.last_deploy_sha` and the app's status, an environment deploy writes
//! the environment's own row.
//!
//! One row's lifecycle is [`crate::models::DeployStatus`]:
//!
//! ```mermaid
//! stateDiagram-v2
//!   [*] --> Queued: caller pre-creates the row (rollback, env deploy)
//!   [*] --> Building: a background tip deploy creates its own row
//!   Queued --> Building: the pipeline's first step
//!   Queued --> Deploying: a step that stages straight away
//!   Building --> Deploying: stage/activate phase
//!   Building --> Success: deploy live
//!   Deploying --> Success: deploy live
//!   Queued --> Failed: claim timeout, step failure
//!   Building --> Failed: step failure
//!   Deploying --> Failed: step failure
//!   Queued --> Cancelled: operator stop (`mark_deploy_cancelled`)
//!   Building --> Cancelled: operator stop
//!   Deploying --> Cancelled: operator stop
//!   Queued --> Stalled: the sweep (`fail_stuck_deploys`) found the row dead
//!   Building --> Stalled: the sweep found the row dead
//!   Deploying --> Stalled: the sweep found the row dead
//! ```
//!
//! `success`, `failed`, `cancelled` and `stalled` are terminal:
//! `upsert_deploy` carries the table as `status IN (…)`, so a late log line, a
//! stalled-sweep or a second stop is refused instead of rewriting a finished
//! row.

use std::collections::HashSet;

use sqlx::SqlitePool;

use crate::models::{
    new_id, now_iso, AppStatus, Deploy, DeployIntent, DeployStatus, DeployWrite, StatusWrite,
    WriteGuard,
};

use super::apps::{record_app_deploy_sha, status_list, write_app_status};
use super::environments::{mark_environment_deployed, write_environment_status};

/// Columns every `deploy` query selects, in [`Deploy`] order.
const DEPLOY_COLS: &str = "id, app_id, environment_id, sha, status, intent, actor, log, error, \
     created_at, updated_at, workload_issuer, workload_federated_issuer, workload_subject";

/// The target's `last_error` when the sweep, not the run, closed a deploy.
const STALLED_SUMMARY: &str = "deploy stalled (host interrupted or timed out)";

/// The only states a running deploy can be closed from (the terminal writers:
/// stop endpoint, stall sweep, the run itself).
const IN_FLIGHT: &[DeployStatus] = &[
    DeployStatus::Queued,
    DeployStatus::Building,
    DeployStatus::Deploying,
];

/// Newest deploy rows without their build logs: what the reconcile loop
/// needs for the in-flight check (T1.6). `list_deploys` drags 20 full
/// build logs every 5 s per app just to answer "is a deploy running".
/// Production only: a preview build is never what "the app is deploying"
/// means, and the app's own status must not follow it.
pub async fn latest_deploy_status(
    pool: &SqlitePool,
    app_id: &str,
) -> sqlx::Result<Vec<(DeployStatus, String)>> {
    sqlx::query_as::<_, (DeployStatus, String)>(
        r#"SELECT status, updated_at FROM deploy
           WHERE app_id = ? AND environment_id IS NULL
           ORDER BY created_at DESC LIMIT 5"#,
    )
    .bind(app_id)
    .fetch_all(pool)
    .await
}

/// The newest deploy row of one environment, if any (`sha` is what a tip
/// deploy dedupes against, `updated_at` its idle clock).
pub async fn latest_deploy_status_for_env(
    pool: &SqlitePool,
    environment_id: &str,
) -> sqlx::Result<Vec<(DeployStatus, String)>> {
    sqlx::query_as::<_, (DeployStatus, String)>(
        r#"SELECT status, updated_at FROM deploy
           WHERE environment_id = ? ORDER BY created_at DESC LIMIT 5"#,
    )
    .bind(environment_id)
    .fetch_all(pool)
    .await
}

/// One target clause for both cases, always bound once: SQLite's `IS` is
/// `=` for non-null values and `IS NULL` when the bound value is NULL, so
/// production (`None`) and one environment (`Some(id)`) share the statement
/// and its single parameter.
const TARGET_CLAUSE: &str = "environment_id IS ?";

/// How many of a target's newest rows the automatic-deploy budget reads. The
/// rule only needs the trailing failure streak (and the row that ended it),
/// so a bounded window is enough; a push/rollback older than this cannot
/// still be the reason a tip is blocked.
const AUTO_DEPLOY_ROWS: i64 = 50;

/// The budget's read, its parameters bound in order: `app_id`,
/// `environment_id`, limit. The window is served by
/// `idx_deploy_target_created` (app, target, newest first) with no sort — the
/// test below pins that plan.
fn auto_deploy_sql() -> String {
    format!(
        "SELECT sha, status, intent FROM deploy \
         WHERE app_id = ? AND {TARGET_CLAUSE} \
         ORDER BY created_at DESC, rowid DESC LIMIT ?"
    )
}

/// The newest deploy rows of one target, newest first (the caller reverses
/// them for [`crate::deploy::auto_deploy::evaluate`]). Only the three columns
/// the rule reads are selected — never the build logs.
pub async fn auto_deploy_rows(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: Option<&str>,
) -> sqlx::Result<Vec<(Option<String>, DeployStatus, DeployIntent)>> {
    sqlx::query_as(sqlx::AssertSqlSafe(auto_deploy_sql()))
        .bind(app_id)
        .bind(environment_id)
        .bind(AUTO_DEPLOY_ROWS)
        .fetch_all(pool)
        .await
}

/// Deploy history for the live stream (T1.7): same rows as `list_deploys`
/// but without build-log text, except the newest row when it is still in
/// flight (its live log is what the panel shows). Finished rows' logs come
/// from `get_deploy_log` on demand instead of riding every stream frame.
/// `environment_id` selects a preview's history; `None` is production.
pub async fn list_deploys_lean(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: Option<&str>,
) -> sqlx::Result<Vec<Deploy>> {
    // Select the log only for the newest row, and only while it is in
    // flight: reading 20 full build logs to blank 19 of them costs the same
    // SQLite work as the fat query this replaced.
    let sql = format!(
        r#"SELECT id, app_id, environment_id, sha, status, intent, actor,
                  CASE WHEN rn = 1 AND status IN ('building', 'deploying') THEN log ELSE '' END AS log,
                  error, created_at, updated_at, workload_issuer, workload_federated_issuer,
                  workload_subject
           FROM (SELECT d.*, ROW_NUMBER() OVER (ORDER BY created_at DESC) AS rn
                 FROM deploy d WHERE d.app_id = ? AND d.{TARGET_CLAUSE}
                 ORDER BY created_at DESC LIMIT 20)
           ORDER BY created_at DESC"#,
    );
    sqlx::query_as::<_, Deploy>(sqlx::AssertSqlSafe(sql))
        .bind(app_id)
        .bind(environment_id)
        .fetch_all(pool)
        .await
}

/// One deploy's build log, fetched on demand when its panel opens (T1.7).
/// Finished deploys never change, so callers may cache this forever.
pub async fn get_deploy_log(
    pool: &SqlitePool,
    app_id: &str,
    deploy_id: &str,
) -> sqlx::Result<Option<String>> {
    let row: Option<(String,)> =
        sqlx::query_as::<_, (String,)>(r#"SELECT log FROM deploy WHERE id = ? AND app_id = ?"#)
            .bind(deploy_id)
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(log,)| log))
}

/// One deploy row of `app_id`: the stop endpoint's ownership check (a token is
/// only tripped for a row this app owns) and its status read.
pub async fn get_deploy(
    pool: &SqlitePool,
    app_id: &str,
    deploy_id: &str,
) -> sqlx::Result<Option<Deploy>> {
    let sql = format!("SELECT {DEPLOY_COLS} FROM deploy WHERE id = ? AND app_id = ? LIMIT 1");
    sqlx::query_as::<_, Deploy>(sqlx::AssertSqlSafe(sql))
        .bind(deploy_id)
        .bind(app_id)
        .fetch_optional(pool)
        .await
}

/// Close an in-flight row with the operator's line, as `cancelled` (not
/// `failed`: the run did not fail, the operator stopped it). `false` = the row
/// was not in flight (it finished between the read and this update), so
/// nothing was stopped.
pub async fn mark_deploy_cancelled(
    pool: &SqlitePool,
    app_id: &str,
    deploy_id: &str,
) -> sqlx::Result<bool> {
    let ts = now_iso();
    let res = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE deploy SET status = ?, log = log || ?, error = ?, updated_at = ? \
         WHERE id = ? AND app_id = ? AND status IN ({})",
        status_list(IN_FLIGHT),
    )))
    .bind(DeployStatus::Cancelled.as_str())
    .bind(format!("ERROR: {}\n", crate::deploy::cancel::CANCELLED))
    .bind(crate::deploy::cancel::CANCELLED)
    .bind(&ts)
    .bind(deploy_id)
    .bind(app_id)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Deploy history: `environment_id = None` is the app's production history,
/// `Some` is one preview environment's.
pub async fn list_deploys(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: Option<&str>,
) -> sqlx::Result<Vec<Deploy>> {
    let sql = format!(
        "SELECT {DEPLOY_COLS} FROM deploy WHERE app_id = ? AND {TARGET_CLAUSE} \
         ORDER BY created_at DESC LIMIT 20",
    );
    sqlx::query_as::<_, Deploy>(sqlx::AssertSqlSafe(sql))
        .bind(app_id)
        .bind(environment_id)
        .fetch_all(pool)
        .await
}

/// Restorable release pointer: a successful deploy row for this sha, in one
/// target (`environment_id = None` is production). Rollback re-runs the
/// pipeline at the old sha — no separate state.
pub async fn get_success_deploy(
    pool: &SqlitePool,
    app_id: &str,
    sha: &str,
    environment_id: Option<&str>,
) -> sqlx::Result<Option<Deploy>> {
    let sql = format!(
        "SELECT {DEPLOY_COLS} FROM deploy \
         WHERE app_id = ? AND sha = ? AND status = ? AND {TARGET_CLAUSE} \
         ORDER BY created_at DESC LIMIT 1"
    );
    sqlx::query_as::<_, Deploy>(sqlx::AssertSqlSafe(sql))
        .bind(app_id)
        .bind(sha)
        .bind(DeployStatus::Success.as_str())
        .bind(environment_id)
        .fetch_optional(pool)
        .await
}

/// The newest successful production deploy of `sha` recorded as a one-off
/// branch deploy. Rollback and the tip sweep need the ref such a run came
/// from even after a later `rollback`/`redeploy` success row became the newest
/// row at that sha.
pub async fn get_success_branch_deploy(
    pool: &SqlitePool,
    app_id: &str,
    sha: &str,
) -> sqlx::Result<Option<Deploy>> {
    let sql = format!(
        "SELECT {DEPLOY_COLS} FROM deploy          WHERE app_id = ? AND sha = ? AND status = ? AND intent = ? AND {TARGET_CLAUSE}          ORDER BY created_at DESC LIMIT 1"
    );
    sqlx::query_as::<_, Deploy>(sqlx::AssertSqlSafe(sql))
        .bind(app_id)
        .bind(sha)
        .bind(DeployStatus::Success.as_str())
        .bind(DeployIntent::Branch.as_str())
        .bind(None::<&str>)
        .fetch_optional(pool)
        .await
}

/// Persist the measured tenant builder stage on one deploy row (monotonic
/// install/build milliseconds). The update never touches `status`, `log` or
/// the `created_at`→`updated_at` span, and only applies while the row is
/// still in flight: a sweep that already closed it keeps NULL (unknown)
/// instead of attaching a measurement to an abandoned attempt.
pub async fn set_deploy_build_stage_ms(pool: &SqlitePool, id: &str, ms: i64) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE deploy SET build_stage_ms = ? \
         WHERE id = ? AND status IN ('queued', 'building', 'deploying')",
    )
    .bind(ms)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Stamp the workload identity a successful deploy serves: the Cello
/// account issuer, federated issuer and worker subject the fleet reports
/// for the activated config (see `deploy::oidc_identity`). The stamp rides
/// the success step — called right after the terminal success write — and
/// is itself a guarded writer: the row must still read `success`, so a
/// row another writer already closed (a stop that raced the tail, a sweep)
/// keeps its own story and the stamp reports `false` instead of rewriting
/// it. `true` means the identity landed; `false` means the exchange will
/// fail closed until the next successful deploy, and the caller logs it
/// loudly.
pub async fn record_workload_identity(
    pool: &SqlitePool,
    id: &str,
    identity: &crate::deploy::oidc_identity::WorkloadIdentity,
) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE deploy SET workload_issuer = ?, workload_federated_issuer = ?, workload_subject = ? \
         WHERE id = ? AND status = 'success'",
    )
    .bind(&identity.issuer)
    .bind(&identity.federated_issuer)
    .bind(&identity.subject)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// What one [`upsert_deploy`] did: the row's id, whether the write landed,
/// and — when it did not — the terminal status that closed the row first.
pub struct DeployUpsert {
    pub id: String,
    pub outcome: DeployWrite,
}

/// Create or continue one deploy row. `environment_id = None` keeps the
/// production transitions (app status + `app.last_deploy_sha`); a preview
/// deploy writes the environment's status, sha and error instead, so it can
/// never move the app's.
///
/// The status write carries [`DeployStatus::predecessors`] as
/// `status IN (…)`, so a run whose row was closed as `failed` by the stall
/// sweep or the stop endpoint cannot resurrect it as `building`: the write is
/// refused, the log line is not appended, and the caller learns which
/// terminal status won.
pub async fn upsert_deploy(
    pool: &SqlitePool,
    id: Option<&str>,
    app_id: &str,
    environment_id: Option<&str>,
    status: DeployStatus,
    sha: Option<&str>,
    append_log: &str,
) -> sqlx::Result<DeployUpsert> {
    let ts = now_iso();
    if let Some(id) = id {
        if let Some(existing) = sqlx::query_as::<_, Deploy>(sqlx::AssertSqlSafe(format!(
            "SELECT {DEPLOY_COLS} FROM deploy WHERE id = ? AND app_id = ?"
        )))
        .bind(id)
        .bind(app_id)
        .fetch_optional(pool)
        .await?
        {
            // Keep the tail — deploy logs grow with every push and the UI
            // collapsible must stay cheap.
            let combined = format!("{}{append_log}", existing.log);
            let log = crate::deploy::lifecycle::tail_utf8(&combined, 64 * 1024).to_string();
            let sql = format!(
                "UPDATE deploy SET status = ?, sha = COALESCE(?, sha), log = ?, error = ?, \
                 updated_at = ? \
                 WHERE id = ? AND app_id = ? AND status IN ({})",
                status_list(status.predecessors()),
            );
            let done = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(status.as_str())
                .bind(sha)
                .bind(&log)
                .bind(close_error(status, append_log))
                .bind(&ts)
                .bind(id)
                .bind(app_id)
                .execute(pool)
                .await?;
            if done.rows_affected() == 0 {
                let current: Option<(DeployStatus,)> =
                    sqlx::query_as("SELECT status FROM deploy WHERE id = ?")
                        .bind(id)
                        .fetch_optional(pool)
                        .await?;
                let current = current.map(|(status,)| status).unwrap_or(existing.status);
                return Ok(DeployUpsert {
                    id: id.to_string(),
                    outcome: DeployWrite::Refused { current },
                });
            }
            apply_status(pool, app_id, environment_id, status, sha).await?;
            return Ok(DeployUpsert {
                id: id.to_string(),
                outcome: DeployWrite::Applied,
            });
        }
    }
    let id = new_id();
    insert_deploy(
        pool,
        NewDeploy {
            app_id,
            environment_id,
            id: &id,
            intent: DeployIntent::Deploy,
            actor: None,
            log: append_log,
            sha,
            status,
        },
    )
    .await?;
    apply_status(pool, app_id, environment_id, status, sha).await?;
    Ok(DeployUpsert {
        id,
        outcome: DeployWrite::Applied,
    })
}

/// One row's first write: what `upsert_deploy`'s create path and
/// [`queue_deploy`] both need, which differs only in the intent recorded.
struct NewDeploy<'a> {
    id: &'a str,
    app_id: &'a str,
    environment_id: Option<&'a str>,
    status: DeployStatus,
    intent: DeployIntent,
    actor: Option<&'a str>,
    sha: Option<&'a str>,
    log: &'a str,
}

/// The one INSERT of a deploy row.
async fn insert_deploy(pool: &SqlitePool, row: NewDeploy<'_>) -> sqlx::Result<()> {
    let ts = now_iso();
    sqlx::query(
        "INSERT INTO deploy (id, app_id, environment_id, sha, status, intent, actor, log, error, \
         created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(row.id)
    .bind(row.app_id)
    .bind(row.environment_id)
    .bind(row.sha)
    .bind(row.status.as_str())
    .bind(row.intent.as_str())
    .bind(row.actor)
    .bind(row.log)
    .bind(close_error(row.status, row.log))
    .bind(&ts)
    .bind(&ts)
    .execute(pool)
    .await?;
    Ok(())
}

/// The one-line error a terminal row carries: the first `ERROR:` line of the
/// text that closed it, with the log marker stripped. `None` for a successful
/// or in-flight write — a later line can never become the row's error, because
/// a terminal row refuses every write after it.
fn close_error(status: DeployStatus, appended: &str) -> Option<&str> {
    if !status.is_terminal() {
        return None;
    }
    appended
        .lines()
        .find_map(|line| line.strip_prefix("ERROR: "))
        .map(str::trim)
        .filter(|line| !line.is_empty())
}

/// Pre-create the queued row a caller watches, recording *why* the run
/// exists: a rollback or an environment redeploy. The pipeline continues the
/// same row (`upsert_deploy`) and never rewrites its intent — the reason a
/// deploy exists is settled when the row is created. A row created by
/// `upsert_deploy` itself is a plain [`DeployIntent::Deploy`]: a push, a web
/// commit or the tip sweep.
pub async fn queue_deploy(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: Option<&str>,
    intent: DeployIntent,
    sha: &str,
    actor: Option<&str>,
) -> sqlx::Result<String> {
    let id = new_id();
    let log = "▸ queued behind the app's running deploy\n";
    insert_deploy(
        pool,
        NewDeploy {
            app_id,
            environment_id,
            id: &id,
            intent,
            actor,
            log,
            sha: Some(sha),
            status: DeployStatus::Queued,
        },
    )
    .await?;
    apply_status(
        pool,
        app_id,
        environment_id,
        DeployStatus::Queued,
        Some(sha),
    )
    .await?;
    Ok(id)
}

/// The success transition of a deploy's target: the sha it now serves, and
/// `running` while it still wants to run (production: the app; a preview: its
/// environment). This is what makes the target routable at the edge
/// (`edge_table::serves`, `edge::env_live`), so a deploy calls it and pushes
/// the route table *before* its row reads `success`: a client that waits for
/// the row must find the edge already routing (the success upsert re-applies
/// it idempotently).
pub async fn mark_deploy_live(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: Option<&str>,
    sha: &str,
) -> sqlx::Result<()> {
    match environment_id {
        // `mark_environment_deployed` records the sha unconditionally and
        // flips to running only while still wanted.
        Some(environment_id) => mark_environment_deployed(pool, environment_id, sha)
            .await
            .map(|_| ()),
        None => {
            record_app_deploy_sha(pool, app_id, sha).await?;
            write_app_status(
                pool,
                app_id,
                AppStatus::Running,
                None,
                Some(sha),
                WriteGuard::Wanted,
            )
            .await?;
            Ok(())
        }
    }
}

/// Where a deploy row's status lands: the app (production) or its
/// environment (preview). Every write is stop-race safe: the sha lands even
/// when a stop raced the deploy, but `running`/`failed`/in-flight only apply
/// while the target still wants to run — a stop (or delete) in the window
/// must win over the deploy's status flip. The status itself is still the
/// target machine's table, so an illegal move is refused there too.
///
/// The failure reason stays on the deploy row ([`Deploy::error`]) and is not
/// copied onto the target's `last_error`: the deploy history paints it in its
/// own card, and `last_error` is reserved for operational failures the history
/// cannot show (a fleet that never spawned, a failed import).
async fn apply_status(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: Option<&str>,
    status: DeployStatus,
    sha: Option<&str>,
) -> sqlx::Result<StatusWrite> {
    match status {
        DeployStatus::Success => match (sha, environment_id) {
            (Some(sha), _) => mark_deploy_live(pool, app_id, environment_id, sha)
                .await
                .map(|()| StatusWrite::Applied),
            (None, Some(environment_id)) => {
                write_environment_status(
                    pool,
                    environment_id,
                    AppStatus::Running,
                    None,
                    WriteGuard::Wanted,
                )
                .await
            }
            (None, None) => Ok(StatusWrite::Applied),
        },
        DeployStatus::Failed | DeployStatus::Cancelled | DeployStatus::Stalled => {
            // A stopped run and a stalled one close the deploy as their own
            // status, but the target's chip is `failed` either way: nothing is
            // building for it and the previous release is what still serves.
            write_target_status(pool, app_id, environment_id, AppStatus::Failed).await
        }
        // A queued deploy is work in flight for the target: the chip says
        // building, exactly as the run that holds the claim does.
        DeployStatus::Queued | DeployStatus::Building => {
            write_target_status(pool, app_id, environment_id, AppStatus::Building).await
        }
        DeployStatus::Deploying => {
            write_target_status(pool, app_id, environment_id, AppStatus::Deploying).await
        }
    }
}

/// One chip write on the deploy's target: the app for production, the
/// environment for a preview, always guarded by "still wants to run".
async fn write_target_status(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: Option<&str>,
    next: AppStatus,
) -> sqlx::Result<StatusWrite> {
    match environment_id {
        Some(environment_id) => {
            write_environment_status(pool, environment_id, next, None, WriteGuard::Wanted).await
        }
        None => write_app_status(pool, app_id, next, None, None, WriteGuard::Wanted).await,
    }
}

/// One target whose row the stall sweep just closed: what the automatic-deploy
/// budget must re-read (the host layer emits the pause event — the db layer
/// never calls `host`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalledDeploy {
    pub app_id: String,
    pub environment_id: Option<String>,
}

/// Close one in-flight deploy row whose driving run died with the host
/// (a runner restart left the target attempt orphaned). The boot recovery
/// closes the linked legacy row immediately instead of waiting a full stall
/// budget, so the project's status and deploy log show a failed, retryable
/// deploy. The write is guarded by the transition table like every other
/// terminal writer: a row another writer already closed is left alone.
pub async fn close_orphaned_deploy(
    pool: &SqlitePool,
    deploy_id: &str,
    detail: &str,
) -> sqlx::Result<Option<StalledDeploy>> {
    let sql = format!("SELECT {DEPLOY_COLS} FROM deploy WHERE id = ? LIMIT 1");
    let Some(row) = sqlx::query_as::<_, Deploy>(sqlx::AssertSqlSafe(sql))
        .bind(deploy_id)
        .fetch_optional(pool)
        .await?
    else {
        return Ok(None);
    };
    if !row.status.is_in_flight() {
        return Ok(None);
    }
    let ts = now_iso();
    let log = format!("{}ERROR: {detail}\n", row.log);
    let sql = format!(
        "UPDATE deploy SET status = ?, log = ?, error = ?, updated_at = ? \
         WHERE id = ? AND status IN ({})",
        status_list(IN_FLIGHT),
    );
    let written = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(DeployStatus::Failed.as_str())
        .bind(&log)
        .bind(detail)
        .bind(&ts)
        .bind(&row.id)
        .execute(pool)
        .await?;
    if written.rows_affected() == 0 {
        return Ok(None);
    }
    write_target_status(
        pool,
        &row.app_id,
        row.environment_id.as_deref(),
        AppStatus::Failed,
    )
    .await?;
    Ok(Some(StalledDeploy {
        app_id: row.app_id,
        environment_id: row.environment_id,
    }))
}

/// Sweep deploys whose row has not moved since `older_than_ms`, closing them
/// as `stalled` (not `failed`: nothing in the run reported an error — the host
/// interrupted it or the step timed out). A preview row marks its
/// environment, never the app. The row write
/// is guarded by the transition table, so a row that another writer closed
/// between the read and the update is left alone (and does not touch the
/// target's status). Returns the closed rows' targets: a stall spends the
/// automatic-deploy budget exactly like a failure.
pub async fn fail_stuck_deploys(
    pool: &SqlitePool,
    older_than_ms: i64,
    skip_app_ids: &HashSet<String>,
) -> sqlx::Result<Vec<StalledDeploy>> {
    let rows = sqlx::query_as::<_, Deploy>(sqlx::AssertSqlSafe(format!(
        "SELECT {DEPLOY_COLS} FROM deploy ORDER BY updated_at DESC LIMIT 200"
    )))
    .fetch_all(pool)
    .await?;
    let mut closed = Vec::new();
    for row in rows {
        if skip_app_ids.contains(&row.app_id) {
            continue;
        }
        let st = row.status;
        if !st.is_in_flight() {
            continue;
        }
        let Some(updated) = crate::models::parse_time(&row.updated_at) else {
            continue;
        };
        // A queued row is the bounded wait for the app's claim: it resolves
        // itself within `older_than_ms`, so only twice that is a stall.
        let limit = match st {
            DeployStatus::Queued => older_than_ms.saturating_mul(2),
            _ => older_than_ms,
        };
        if updated > utc_cutoff(limit) {
            continue;
        }
        let log = format!("{}ERROR: {STALLED_SUMMARY}\n", row.log);
        let ts = now_iso();
        let sql = format!(
            "UPDATE deploy SET status = ?, log = ?, error = ?, updated_at = ? \
             WHERE id = ? AND status IN ({})",
            status_list(IN_FLIGHT),
        );
        let written = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(DeployStatus::Stalled.as_str())
            .bind(&log)
            .bind(STALLED_SUMMARY)
            .bind(&ts)
            .bind(&row.id)
            .execute(pool)
            .await?;
        if written.rows_affected() == 0 {
            // Another writer (the stop endpoint, the run itself) got there
            // first: its story stands, and the target keeps its status.
            continue;
        }
        write_target_status(
            pool,
            &row.app_id,
            row.environment_id.as_deref(),
            AppStatus::Failed,
        )
        .await?;
        closed.push(StalledDeploy {
            app_id: row.app_id.clone(),
            environment_id: row.environment_id.clone(),
        });
    }
    Ok(closed)
}

fn utc_cutoff(older_than_ms: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - chrono::Duration::milliseconds(older_than_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{App, DeployIntent};

    async fn seed_app(pool: &SqlitePool, id: &str) -> App {
        let cfg = crate::config::config_for_tests();
        sqlx::query(
            "INSERT INTO app (id, slug, name, user_id, status, subdomain, git_prefix, fleet_bucket, \
             listen_port, internal_port, desired_state, created_at, updated_at) \
             VALUES (?, ?, ?, 'local', 'running', ?, ?, ?, 30000, 30001, 'running', \
             '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .bind(format!("{id}.{}", cfg.base_domain))
        .bind(format!("git/{id}/"))
        .bind(format!("s3://{}/fleets/{id}", cfg.s3_bucket))
        .execute(pool)
        .await
        .expect("seed app");
        crate::db::get_app(pool, id)
            .await
            .expect("read app")
            .expect("row")
    }

    /// The workload stamp lands only on a `success` row: a closed-as-failed
    /// row keeps NULLs instead of gaining an identity that would let the
    /// exchange mint for a deploy that never served.
    #[tokio::test]
    async fn workload_stamp_is_guarded_by_success() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("db");
        let app = seed_app(&pool, "workload").await;
        let mk_identity = || crate::deploy::oidc_identity::WorkloadIdentity {
            issuer: Some("https://shop.example/_cello/oidc/accounts/noite-p-x".to_string()),
            federated_issuer: Some(
                "https://shop.example/_cello/oidc/accounts/noite-p-x/federated".to_string(),
            ),
            subject: "worker:0123456789abcdef0123456789abcdef".to_string(),
        };
        let row = upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Deploying,
            Some("abc1234"),
            "▸ deploying\n",
        )
        .await
        .expect("deploying row");
        // Not success yet: the stamp refuses, the row keeps NULLs.
        assert!(!record_workload_identity(&pool, &row.id, &mk_identity())
            .await
            .expect("stamp attempt"));
        let pending = get_deploy(&pool, &app.id, &row.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(pending.workload_issuer, None);
        // The success write lands, then the stamp applies.
        let done = upsert_deploy(
            &pool,
            Some(&row.id),
            &app.id,
            None,
            DeployStatus::Success,
            Some("abc1234"),
            "deploy complete\n",
        )
        .await
        .expect("success row");
        assert!(done.outcome.is_applied());
        assert!(record_workload_identity(&pool, &row.id, &mk_identity())
            .await
            .expect("stamp"));
        let stamped = get_deploy(&pool, &app.id, &row.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(
            stamped.workload_issuer.as_deref(),
            Some("https://shop.example/_cello/oidc/accounts/noite-p-x")
        );
        assert_eq!(
            stamped.workload_federated_issuer.as_deref(),
            Some("https://shop.example/_cello/oidc/accounts/noite-p-x/federated")
        );
        assert_eq!(
            stamped.workload_subject.as_deref(),
            Some("worker:0123456789abcdef0123456789abcdef")
        );
        // A failed row never gains an identity.
        let failed = upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Failed,
            Some("def5678"),
            "ERROR: boom\n",
        )
        .await
        .expect("failed row");
        assert!(!record_workload_identity(&pool, &failed.id, &mk_identity())
            .await
            .expect("stamp attempt"));
    }

    /// A terminal row is final: the late log line, the stall sweep and the
    /// second stop are refused instead of rewriting a finished deploy — the
    /// bug that let a run resurrect a `failed` row as `building` (only the
    /// "live run owns the token" invariant stood in its way). A stop closes
    /// the row as `cancelled`, not `failed`.
    #[tokio::test]
    async fn a_terminal_deploy_row_never_moves_again() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("db");
        let app = seed_app(&pool, "lifecycle").await;
        let queued = upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Queued,
            Some("abc1234"),
            "▸ queued\n",
        )
        .await
        .expect("queued row");
        assert!(queued.outcome.is_applied());

        let built = upsert_deploy(
            &pool,
            Some(&queued.id),
            &app.id,
            None,
            DeployStatus::Building,
            Some("abc1234"),
            "▸ build\n",
        )
        .await
        .expect("building");
        assert!(built.outcome.is_applied(), "queued -> building is legal");

        // The stop endpoint (no live token) closes the row as `cancelled`.
        assert!(mark_deploy_cancelled(&pool, &app.id, &queued.id)
            .await
            .expect("cancel"));
        let stopped = get_deploy(&pool, &app.id, &queued.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(stopped.status, DeployStatus::Cancelled);
        assert_eq!(stopped.error.as_deref(), Some("cancelled by the operator"));
        assert!(
            stopped.updated_at >= stopped.created_at,
            "the close stamp is the row's last write"
        );
        assert!(
            stopped.log.contains("ERROR: cancelled by the operator"),
            "{}",
            stopped.log
        );

        // A late step log now loses: nothing rewrites the row.
        let late = upsert_deploy(
            &pool,
            Some(&queued.id),
            &app.id,
            None,
            DeployStatus::Deploying,
            Some("abc1234"),
            "▸ late line\n",
        )
        .await
        .expect("late write");
        assert_eq!(
            late.outcome,
            DeployWrite::Refused {
                current: DeployStatus::Cancelled
            }
        );
        let after = get_deploy(&pool, &app.id, &queued.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(after.status, DeployStatus::Cancelled);
        assert!(!after.log.contains("late line"), "{}", after.log);
        assert!(
            !mark_deploy_cancelled(&pool, &app.id, &queued.id)
                .await
                .expect("second cancel"),
            "a finished row is not in flight"
        );

        // Same for a success row.
        let live = upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Success,
            Some("abc1234"),
            "deploy complete\n",
        )
        .await
        .expect("success row");
        let succeeded = get_deploy(&pool, &app.id, &live.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(succeeded.error, None, "a success has no failure line");
        assert!(
            succeeded.updated_at >= succeeded.created_at,
            "a success is a finished run"
        );
        let reopened = upsert_deploy(
            &pool,
            Some(&live.id),
            &app.id,
            None,
            DeployStatus::Building,
            Some("abc1234"),
            "▸ rewrite\n",
        )
        .await
        .expect("reopen attempt");
        assert_eq!(
            reopened.outcome,
            DeployWrite::Refused {
                current: DeployStatus::Success
            }
        );
    }

    /// The stall sweep only closes rows that are still in flight, and only
    /// touches the target's status for a row it actually closed: a row the
    /// stop endpoint already failed keeps its own story.
    #[tokio::test]
    async fn the_stall_sweep_refuses_rows_another_writer_closed() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("db");
        let app = seed_app(&pool, "swept").await;
        let row = upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Building,
            Some("abc1234"),
            "▸ build\n",
        )
        .await
        .expect("row");
        // Age it past the bound.
        let old = (chrono::Utc::now() - chrono::Duration::hours(2))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE deploy SET updated_at = ? WHERE id = ?")
            .bind(&old)
            .bind(&row.id)
            .execute(&pool)
            .await
            .expect("age");
        assert!(mark_deploy_cancelled(&pool, &app.id, &row.id)
            .await
            .expect("cancel first"));
        let swept = fail_stuck_deploys(&pool, 60_000, &HashSet::new())
            .await
            .expect("sweep");
        assert!(swept.is_empty(), "the row was already closed");
        let fresh = get_deploy(&pool, &app.id, &row.id)
            .await
            .expect("read")
            .expect("row");
        assert!(
            fresh.log.contains(crate::deploy::cancel::CANCELLED),
            "the stop's line survives: {}",
            fresh.log
        );
        assert!(!fresh.log.contains("stalled"), "{}", fresh.log);
    }

    /// A caller that can say who asked (a key's attributable label) keeps it
    /// on the row; the automatic pipeline leaves it NULL.
    #[tokio::test]
    async fn a_caller_attributed_deploy_keeps_its_actor() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("db");
        let app = seed_app(&pool, "actor").await;
        let id = queue_deploy(
            &pool,
            &app.id,
            None,
            DeployIntent::Redeploy,
            "abc1234",
            Some("Ada via key ci"),
        )
        .await
        .expect("queue the redeploy");
        let queued = get_deploy(&pool, &app.id, &id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(queued.actor.as_deref(), Some("Ada via key ci"));

        // The lean list query has its own column list; a column it forgets
        // fails the decode at runtime, so it is exercised here too.
        let listed = list_deploys_lean(&pool, &app.id, None).await.expect("list");
        assert_eq!(listed[0].actor.as_deref(), Some("Ada via key ci"));

        // The pipeline continuing the row never rewrites who asked.
        upsert_deploy(
            &pool,
            Some(&id),
            &app.id,
            None,
            DeployStatus::Building,
            Some("abc1234"),
            "\u{25b8} build\n",
        )
        .await
        .expect("advance");
        let running = get_deploy(&pool, &app.id, &id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(running.actor.as_deref(), Some("Ada via key ci"));

        let automatic = queue_deploy(&pool, &app.id, None, DeployIntent::Deploy, "def5678", None)
            .await
            .expect("queue the automatic deploy");
        let auto_row = get_deploy(&pool, &app.id, &automatic)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(auto_row.actor, None);
    }

    /// A row's intent is settled when the row is created: `queue_deploy`
    /// records the trigger, and the pipeline continuing the same row never
    /// rewrites it. A row the pipeline creates itself is a plain deploy.
    #[tokio::test]
    async fn a_deploy_intent_is_set_once_and_never_rewritten() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("db");
        let app = seed_app(&pool, "intent").await;
        let id = queue_deploy(
            &pool,
            &app.id,
            None,
            DeployIntent::Rollback,
            "abc1234",
            None,
        )
        .await
        .expect("queue the rollback");
        let queued = get_deploy(&pool, &app.id, &id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(queued.intent, DeployIntent::Rollback);
        assert_eq!(queued.status, DeployStatus::Queued);

        upsert_deploy(
            &pool,
            Some(&id),
            &app.id,
            None,
            DeployStatus::Building,
            Some("abc1234"),
            "▸ build\n",
        )
        .await
        .expect("the pipeline continues the row");
        let building = get_deploy(&pool, &app.id, &id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(building.intent, DeployIntent::Rollback, "intent is history");

        // A push, a web commit or the tip sweep creates its own row: a plain
        // deploy.
        let pushed = upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Building,
            Some("abc1234"),
            "▸ queued\n",
        )
        .await
        .expect("push row");
        let row = get_deploy(&pool, &app.id, &pushed.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.intent, DeployIntent::Deploy);
    }

    /// The sweep closes a dead row as `stalled` — the host interrupted it or a
    /// step timed out, which is not the same story as a step that failed. The
    /// target's chip still reads `failed` (nothing is building for it), the
    /// stall is the row's own one-line error, and the row is terminal from then
    /// on.
    #[tokio::test]
    async fn the_stall_sweep_closes_a_dead_row_as_stalled() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("db");
        let app = seed_app(&pool, "timeout").await;
        let row = upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Building,
            Some("abc1234"),
            "▸ build: bun run build\n",
        )
        .await
        .expect("row");
        let old = (chrono::Utc::now() - chrono::Duration::hours(2))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE deploy SET updated_at = ? WHERE id = ?")
            .bind(&old)
            .bind(&row.id)
            .execute(&pool)
            .await
            .expect("age");

        assert_eq!(
            fail_stuck_deploys(&pool, 60_000, &HashSet::new())
                .await
                .expect("sweep")
                .len(),
            1
        );

        let stale = get_deploy(&pool, &app.id, &row.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(stale.status, DeployStatus::Stalled);
        assert_eq!(
            stale.error.as_deref(),
            Some("deploy stalled (host interrupted or timed out)")
        );
        assert!(
            stale.updated_at > old,
            "the close moves the row's last write past the age it was given"
        );
        assert!(
            stale
                .log
                .contains("ERROR: deploy stalled (host interrupted or timed out)"),
            "{}",
            stale.log
        );
        let swept_app = crate::db::get_app(&pool, &app.id)
            .await
            .expect("read app")
            .expect("app row");
        assert_eq!(swept_app.status, AppStatus::Failed);
        assert_eq!(
            swept_app.last_error, None,
            "the deploy's reason stays on its row, not on the app"
        );

        // Terminal: neither a late line nor the sweep itself moves it again.
        let late = upsert_deploy(
            &pool,
            Some(&row.id),
            &app.id,
            None,
            DeployStatus::Deploying,
            Some("abc1234"),
            "▸ late line\n",
        )
        .await
        .expect("late write");
        assert_eq!(
            late.outcome,
            DeployWrite::Refused {
                current: DeployStatus::Stalled
            }
        );
        assert_eq!(
            fail_stuck_deploys(&pool, 60_000, &HashSet::new())
                .await
                .expect("second sweep")
                .len(),
            0
        );
    }

    /// The budget's read must not scan and sort an app's whole deploy history:
    /// `idx_deploy_target_created` serves the target filter and the newest-first
    /// window. Without it, every annotated page load and every automatic deploy
    /// paid for the history.
    #[tokio::test]
    async fn the_auto_deploy_read_uses_the_target_index() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let app = seed_app(&pool, "budget-plan").await;
        for sha in ["sha1", "sha2", "sha3"] {
            upsert_deploy(
                &pool,
                None,
                &app.id,
                None,
                DeployStatus::Failed,
                Some(sha),
                "boom",
            )
            .await
            .expect("seed deploy");
        }
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {}",
            auto_deploy_sql().replace('?', "NULL")
        )))
        .fetch_all(&pool)
        .await
        .expect("explain");
        let detail = plan
            .iter()
            .map(|(_, _, _, detail)| detail.as_str())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            detail.contains("idx_deploy_target_created"),
            "the budget read must use the target index, plan was: {detail}"
        );
        assert!(
            !detail.contains("USE TEMP B-TREE"),
            "no sort: the index carries newest-first order, plan was: {detail}"
        );
        pool.close().await;
    }

    /// The measured builder stage is its own persisted fact: it never
    /// inherits the admission→terminal span (queue, staging, activation),
    /// an unknown run stays NULL instead of 0, and a row another writer
    /// already closed keeps what it had.
    #[tokio::test]
    async fn build_stage_measurement_is_its_own_column() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("db");
        let app = seed_app(&pool, "stagemeter").await;
        let queued = upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Queued,
            Some("abc1234"),
            "▸ queued\n",
        )
        .await
        .expect("queue");
        let id = queued.id.clone();
        upsert_deploy(
            &pool,
            Some(&id),
            &app.id,
            None,
            DeployStatus::Building,
            Some("abc1234"),
            "▸ install\n",
        )
        .await
        .expect("building");
        // Backdate admission so the row's `created_at`→`updated_at` span is
        // an hour while the measured builder stage is 250 ms: a value copied
        // from the span would not be 250.
        sqlx::query("UPDATE deploy SET created_at = ? WHERE id = ?")
            .bind("2026-01-01T00:00:00.000Z")
            .bind(&id)
            .execute(&pool)
            .await
            .expect("backdate");
        set_deploy_build_stage_ms(&pool, &id, 250)
            .await
            .expect("persist stage");

        let (ms, created): (Option<i64>, String) =
            sqlx::query_as("SELECT build_stage_ms, created_at FROM deploy WHERE id = ?")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .expect("read row");
        assert_eq!(ms, Some(250), "the measured stage is stored verbatim");
        assert_eq!(
            created, "2026-01-01T00:00:00.000Z",
            "the persisted measurement must not rewrite the row's timestamps"
        );

        // A terminal row does not take a late measurement.
        upsert_deploy(
            &pool,
            Some(&id),
            &app.id,
            None,
            DeployStatus::Success,
            Some("abc1234"),
            "✓ live\n",
        )
        .await
        .expect("close");
        set_deploy_build_stage_ms(&pool, &id, 999)
            .await
            .expect("late write is a no-op");
        let ms: Option<i64> = sqlx::query_scalar("SELECT build_stage_ms FROM deploy WHERE id = ?")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .expect("read after close");
        assert_eq!(ms, Some(250), "a closed row keeps its measurement");

        // A row that never reached the builder stays unknown, never 0.
        let unknown = upsert_deploy(
            &pool,
            None,
            &app.id,
            None,
            DeployStatus::Queued,
            Some("def5678"),
            "▸ queued\n",
        )
        .await
        .expect("second queue");
        let ms: Option<i64> = sqlx::query_scalar("SELECT build_stage_ms FROM deploy WHERE id = ?")
            .bind(&unknown.id)
            .fetch_one(&pool)
            .await
            .expect("read unknown");
        assert_eq!(ms, None, "no builder stage is NULL, never 0");
        pool.close().await;
    }
}
