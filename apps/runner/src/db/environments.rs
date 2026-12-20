//! Preview environment rows: the model the deploy pipeline, the fleet
//! supervisor, the edge and the Caddyfile writer all read.
//!
//! An environment is a second deploy target beside production: its own cello
//! fleet, its own bucket prefix (`envs/<slug>/<label>`) and its own ports, so
//! nothing here ever writes `app.fleet_bucket`, `app.*_port` or
//! `app.last_deploy_sha`.

use sqlx::SqlitePool;

use super::fence::{self, WriteRefusal};
use crate::models::{
    new_id, now_iso, AppEnv, AppStatus, DesiredState, EnvSource, Environment, EnvironmentKind,
    StatusWrite, WriteGuard,
};

/// Columns every `environment` query selects, in [`Environment`] order. Every
/// query joins `app` for the slug (the host shape `<label>.<slug>.<base>` and
/// the fleet's local state dir both need it), aliased as `e`/`a`.
pub(super) const ENV_COLS: &str = r#"e.id, e.app_id, e.label, e.kind, e.git_ref, e.created_by,
    e.fleet_bucket, e.listen_port, e.internal_port, e.status, e.desired_state, e.asleep_since,
    e.woke_at, e.last_deploy_sha, e.last_deployed_at, e.seeded_at, e.public, e.last_error, e.deployed_config,
    e.created_at, e.updated_at, a.slug AS app_slug"#;

/// SQL predicate matching only the kinds [`EnvironmentKind`] can decode. A
/// boot teardown that failed leaves retired `kind='workspace'` rows behind, and
/// one such row must not break every listing; the teardown itself reads its
/// rows field by field (`crate::transfer::env_teardown`) and deletes them by id
/// ([`delete_environment_row`]).
fn decodable_kinds() -> String {
    let kinds = EnvironmentKind::ALL
        .iter()
        .map(|kind| format!("'{}'", kind.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    format!("e.kind IN ({kinds})")
}

/// What the edge and the Caddyfile writer need about one environment, from one
/// query: identity, host label, fleet ports and whether it should be routed.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct EnvironmentRoute {
    pub id: String,
    pub app_id: String,
    pub app_slug: String,
    pub label: String,
    pub git_ref: String,
    pub listen_port: Option<i64>,
    pub public: bool,
    pub desired_state: DesiredState,
    pub asleep_since: Option<String>,
    pub last_deployed_at: Option<String>,
}

const ROUTE_COLS: &str = r#"e.id, e.app_id, a.slug AS app_slug, e.label, e.git_ref, e.listen_port,
    e.public, e.desired_state, e.asleep_since, e.last_deployed_at"#;

/// Everything a new environment row needs.
pub struct NewEnvironment<'a> {
    pub app_id: &'a str,
    /// The owning app's slug: the bucket prefix is `envs/<slug>/<label>`.
    pub slug: &'a str,
    pub label: &'a str,
    pub kind: EnvironmentKind,
    pub git_ref: &'a str,
    pub created_by: &'a str,
    pub listen: i64,
    pub internal: i64,
}

pub async fn create_environment(
    pool: &SqlitePool,
    cfg: &crate::config::Config,
    new: NewEnvironment<'_>,
) -> sqlx::Result<Environment> {
    let id = new_id();
    let ts = now_iso();
    sqlx::query(
        r#"INSERT INTO environment (
            id, app_id, label, kind, git_ref, created_by, fleet_bucket,
            listen_port, internal_port, desired_state, created_at, updated_at
          ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'running', ?, ?)"#,
    )
    .bind(&id)
    .bind(new.app_id)
    .bind(new.label)
    .bind(new.kind.as_str())
    .bind(new.git_ref)
    .bind(new.created_by)
    .bind(cfg.envs_uri(new.slug, new.label))
    .bind(new.listen)
    .bind(new.internal)
    .bind(&ts)
    .bind(&ts)
    .execute(pool)
    .await?;
    get_environment(pool, &id)
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

/// The bucket of one environment: `s3://<bucket>/envs/<slug>/<label>`. Built by
/// `Config::envs_uri` where the row is created; a live row carries it in
/// `fleet_bucket`.
pub async fn get_environment(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<Environment>> {
    let kinds = decodable_kinds();
    let sql = format!(
        "SELECT {ENV_COLS} FROM environment e JOIN app a ON a.id = e.app_id \
         WHERE {kinds} AND e.id = ?"
    );
    sqlx::query_as::<_, Environment>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn get_environment_by_label(
    pool: &SqlitePool,
    app_id: &str,
    label: &str,
) -> sqlx::Result<Option<Environment>> {
    let kinds = decodable_kinds();
    let sql = format!(
        "SELECT {ENV_COLS} FROM environment e JOIN app a ON a.id = e.app_id \
         WHERE {kinds} AND e.app_id = ? AND e.label = ?"
    );
    sqlx::query_as::<_, Environment>(sqlx::AssertSqlSafe(sql))
        .bind(app_id)
        .bind(label)
        .fetch_optional(pool)
        .await
}

/// The environment tracking one git ref in an app. `git_ref` is not unique:
/// while a deleted branch's row is being torn down (the wipe runs in its own
/// task), the branch can already be re-created and mint a second row for the
/// same ref with a suffixed label. The newest row is the live one — deploying
/// or tearing down into the dying row would hit a prefix that is being
/// emptied. `created_at` is millisecond ISO-8601, so `id` breaks a tie
/// deterministically.
pub async fn get_environment_by_ref(
    pool: &SqlitePool,
    app_id: &str,
    git_ref: &str,
) -> sqlx::Result<Option<Environment>> {
    let kinds = decodable_kinds();
    let sql = format!(
        "SELECT {ENV_COLS} FROM environment e JOIN app a ON a.id = e.app_id \
         WHERE {kinds} AND e.app_id = ? AND e.git_ref = ? \
         ORDER BY e.created_at DESC, e.id DESC LIMIT 1"
    );
    sqlx::query_as::<_, Environment>(sqlx::AssertSqlSafe(sql))
        .bind(app_id)
        .bind(git_ref)
        .fetch_optional(pool)
        .await
}

pub async fn list_environments(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Vec<Environment>> {
    let kinds = decodable_kinds();
    let sql = format!(
        "SELECT {ENV_COLS} FROM environment e JOIN app a ON a.id = e.app_id \
         WHERE {kinds} AND e.app_id = ? ORDER BY e.created_at DESC"
    );
    sqlx::query_as::<_, Environment>(sqlx::AssertSqlSafe(sql))
        .bind(app_id)
        .fetch_all(pool)
        .await
}

/// Every environment of every app: what the reconcile loop walks to spawn
/// fleets and route the edge.
pub async fn list_all_environments(pool: &SqlitePool) -> sqlx::Result<Vec<Environment>> {
    let kinds = decodable_kinds();
    let sql = format!(
        "SELECT {ENV_COLS} FROM environment e JOIN app a ON a.id = e.app_id \
         WHERE {kinds} ORDER BY e.created_at ASC"
    );
    sqlx::query_as::<_, Environment>(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
}

/// Every environment the edge should route (the Caddyfile writer and the TLS
/// gate read these once per reconcile).
pub async fn list_environment_routes(pool: &SqlitePool) -> sqlx::Result<Vec<EnvironmentRoute>> {
    let kinds = decodable_kinds();
    let sql = format!(
        "SELECT {ROUTE_COLS} FROM environment e JOIN app a ON a.id = e.app_id \
         WHERE {kinds} ORDER BY e.label"
    );
    sqlx::query_as::<_, EnvironmentRoute>(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
}

/// One environment by host: `<label>.<slug>` is the routing identity, so this
/// is what `tls_ask` and the access gate resolve a request host with.
pub async fn environment_route(
    pool: &SqlitePool,
    slug: &str,
    label: &str,
) -> sqlx::Result<Option<EnvironmentRoute>> {
    let kinds = decodable_kinds();
    let sql = format!(
        "SELECT {ROUTE_COLS} FROM environment e JOIN app a ON a.id = e.app_id \
         WHERE {kinds} AND a.slug = ? AND e.label = ?"
    );
    sqlx::query_as::<_, EnvironmentRoute>(sqlx::AssertSqlSafe(sql))
        .bind(slug)
        .bind(label)
        .fetch_optional(pool)
        .await
}

/// Every row's fleet ports, regardless of kind. A retired row's pair may
/// still be bound by an orphaned fleet, so the allocator
/// ([`super::alloc::next_ports_in`]) must keep reserving it even though model
/// reads skip the row.
pub async fn list_environment_ports(
    pool: &SqlitePool,
) -> sqlx::Result<Vec<(Option<i64>, Option<i64>)>> {
    sqlx::query_as("SELECT listen_port, internal_port FROM environment")
        .fetch_all(pool)
        .await
}

/// Every row's fleet ports with its owning app: the cloud egress fence
/// allows each fleet's own loopback ports only to its project uid
/// (`host::netisolation::cloud_own_ports`), so it needs the app behind
/// every pair.
pub async fn list_environment_ports_scoped(
    pool: &SqlitePool,
) -> sqlx::Result<Vec<(String, Option<i64>, Option<i64>)>> {
    sqlx::query_as("SELECT app_id, listen_port, internal_port FROM environment")
        .fetch_all(pool)
        .await
}

/// Every label under one app, regardless of kind: the unique `(app_id, label)`
/// index does not filter, so a label a retired row still holds must be
/// suffixed instead of colliding on insert.
pub async fn list_environment_labels(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT label FROM environment WHERE app_id = ?")
        .bind(app_id)
        .fetch_all(pool)
        .await
}

/// Remove one environment row without reading it back. The boot teardown of
/// retired rows needs this: `EnvironmentKind` can no longer decode a
/// `workspace` row, so the row is never loaded as a model.
///
/// This is a metadata writer the transfer export reads, so it takes the
/// project's migration barrier: one `BEGIN IMMEDIATE` over the sealed
/// overrides, the cohost skip-state, the persisted divert hold and the row.
/// A quiesce either serializes behind this commit (the deletion is part of the
/// certified snapshot) or the live fence refuses it and nothing is removed —
/// the same rule the env/limit writers follow. A row that is already gone is
/// a clean no-op (a second teardown run).
pub async fn delete_environment_row(pool: &SqlitePool, id: &str) -> Result<(), WriteRefusal> {
    // The owning project never changes; resolving it before the transaction
    // cannot open a fence window, and a missing row has nothing to delete.
    let app_id: Option<String> = sqlx::query_scalar("SELECT app_id FROM environment WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    let Some(app_id) = app_id else {
        return Ok(());
    };
    let mut tx = fence::begin_write(pool, &app_id).await?;
    crate::db::delete_environment_hashes(&mut *tx, id).await?;
    // A persisted divert hold names its environment without an FK: clear it
    // with the row, or it would linger until a boot sweep calls it stale.
    crate::deployment_target::clear_divert_holds_for_environment(&mut tx, id).await?;
    // Sealed override values go with the environment (stack spec §4.8): the
    // rows are keyed by environment id with no FK cascade, and a re-created
    // name must never resurrect a dead secret. Same transaction as the row, so
    // a crash cannot leave one without the other.
    sqlx::query("DELETE FROM env_secret WHERE owner_kind = 'environment' AND owner_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM environment WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Toggle members-only/public. Returns the updated row.
pub async fn set_environment_public(
    pool: &SqlitePool,
    id: &str,
    public: bool,
) -> sqlx::Result<Option<Environment>> {
    sqlx::query("UPDATE environment SET public = ?, updated_at = ? WHERE id = ?")
        .bind(i64::from(public))
        .bind(now_iso())
        .bind(id)
        .execute(pool)
        .await?;
    get_environment(pool, id).await
}

/// Record that a preview's auto-seed applied. Redeploys skip the seed while
/// this stamp stands; only a fresh environment row (new storage) seeds again.
/// Stamps unconditionally: the caller seeds exactly when the stamp is absent.
pub async fn mark_environment_seeded(pool: &SqlitePool, id: &str) -> sqlx::Result<()> {
    let now = now_iso();
    sqlx::query("UPDATE environment SET seeded_at = ?, updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Park an environment (scale to zero), like `set_app_asleep`: one statement,
/// the timestamp and the badge together, only from a status the table allows.
pub async fn set_environment_asleep(pool: &SqlitePool, id: &str) -> sqlx::Result<StatusWrite> {
    let now = now_iso();
    let sql = format!(
        "UPDATE environment SET asleep_since = ?, status = ?, updated_at = ? \
         WHERE id = ? AND status IN ({})",
        super::apps::status_list(AppStatus::Sleeping.predecessors())
    );
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&now)
        .bind(AppStatus::Sleeping.as_str())
        .bind(&now)
        .bind(id)
        .execute(pool)
        .await?;
    if done.rows_affected() > 0 {
        return Ok(StatusWrite::Applied);
    }
    let current: Option<(AppStatus,)> =
        sqlx::query_as("SELECT status FROM environment WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(StatusWrite::Refused {
        current: current
            .map(|(status,)| status)
            .unwrap_or(AppStatus::Pending),
    })
}

pub async fn set_environment_awake(pool: &SqlitePool, id: &str) -> sqlx::Result<()> {
    let now = now_iso();
    sqlx::query(
        "UPDATE environment SET asleep_since = NULL, woke_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&now)
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The one writer of `environment.status` — the same machine as
/// [`crate::models::AppStatus`], with the environment's own columns. See
/// [`crate::db::write_app_status`] for the rule; the transition table is the
/// same, so a preview's badge can never reach a state an app's cannot.
pub async fn write_environment_status(
    pool: &SqlitePool,
    id: &str,
    next: AppStatus,
    last_error: Option<&str>,
    guard: WriteGuard,
) -> sqlx::Result<StatusWrite> {
    let predecessors = match guard {
        WriteGuard::From(states) => states,
        _ => next.predecessors(),
    };
    let mut sql = format!(
        "UPDATE environment SET status = ?, last_error = ?, updated_at = ? \
         WHERE id = ? AND status IN ({})",
        super::apps::status_list(predecessors)
    );
    if guard == WriteGuard::Wanted {
        sql.push_str(" AND desired_state = 'running'");
    }
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(next.as_str())
        .bind(last_error)
        .bind(now_iso())
        .bind(id)
        .execute(pool)
        .await?;
    if done.rows_affected() > 0 {
        return Ok(StatusWrite::Applied);
    }
    let current: Option<(AppStatus,)> =
        sqlx::query_as("SELECT status FROM environment WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(StatusWrite::Refused {
        current: current
            .map(|(status,)| status)
            .unwrap_or(AppStatus::Pending),
    })
}

/// A successful deploy: the environment is live at this sha. `last_deploy_sha`
/// is the environment's own, never the app's. The sha lands even when a stop
/// raced the deploy (tip dedup); `running` (and the error/asleep clearing)
/// only applies while the environment still wants to run, in one statement
/// so the stop cannot slip between the two, and only from a state the
/// transition table allows.
pub async fn mark_environment_deployed(
    pool: &SqlitePool,
    id: &str,
    sha: &str,
) -> sqlx::Result<StatusWrite> {
    let ts = now_iso();
    let sql = format!(
        "UPDATE environment SET status = CASE WHEN desired_state = 'running' THEN 'running' ELSE status END, \
         last_deploy_sha = ?, last_deployed_at = ?, \
         last_error = CASE WHEN desired_state = 'running' THEN NULL ELSE last_error END, \
         asleep_since = CASE WHEN desired_state = 'running' THEN NULL ELSE asleep_since END, \
         updated_at = ? WHERE id = ? AND (desired_state != 'running' OR status IN ({}))",
        super::apps::status_list(AppStatus::Running.predecessors())
    );
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(sha)
        .bind(&ts)
        .bind(&ts)
        .bind(id)
        .execute(pool)
        .await?;
    if done.rows_affected() > 0 {
        return Ok(StatusWrite::Applied);
    }
    let current: Option<(AppStatus,)> =
        sqlx::query_as("SELECT status FROM environment WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(StatusWrite::Refused {
        current: current
            .map(|(status,)| status)
            .unwrap_or(AppStatus::Pending),
    })
}

/// Instance-wide environment count: the `RUNNER_MAX_ENVIRONMENTS` cap.
pub async fn count_environments(pool: &SqlitePool) -> sqlx::Result<i64> {
    let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM environment")
        .fetch_one(pool)
        .await?;
    Ok(n)
}

/// Environments one app already has: the `RUNNER_MAX_ENVIRONMENTS_PER_APP`
/// cap, enforced at create so an API key cannot slip past the UI's check.
pub async fn count_environments_for_app(pool: &SqlitePool, app_id: &str) -> sqlx::Result<i64> {
    let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM environment WHERE app_id = ?")
        .bind(app_id)
        .fetch_one(pool)
        .await?;
    Ok(n)
}

/// One environment's overrides only (`environment_env` rows), provisioned
/// rows included: served with values like any other setting
/// (single-operator premise; the control worker redacts values for the
/// UI).
pub async fn list_env_override(
    pool: &SqlitePool,
    environment_id: &str,
) -> sqlx::Result<Vec<AppEnv>> {
    sqlx::query_as::<_, AppEnv>(
        "SELECT environment_id AS app_id, name, value, updated_at, source FROM environment_env \
         WHERE environment_id = ? ORDER BY name",
    )
    .bind(environment_id)
    .fetch_all(pool)
    .await
}

/// One override with its source marker, for the provision helpers.
pub async fn get_env_override(
    pool: &SqlitePool,
    environment_id: &str,
    name: &str,
) -> sqlx::Result<Option<AppEnv>> {
    sqlx::query_as::<_, AppEnv>(
        "SELECT environment_id AS app_id, name, value, updated_at, source FROM environment_env \
         WHERE environment_id = ? AND name = ?",
    )
    .bind(environment_id)
    .bind(name)
    .fetch_optional(pool)
    .await
}

/// Set one preview override. Guarded exactly like the app's own rows: the
/// preview takes the owning project's fence, and the plaintext/sealed pair
/// commits in one transaction.
pub async fn set_env_override(
    pool: &SqlitePool,
    environment_id: &str,
    name: &str,
    value: &str,
) -> Result<(), WriteRefusal> {
    let app_id = crate::db::env::environment_project(pool, environment_id)
        .await
        .map_err(WriteRefusal::Sql)?;
    let mut tx = fence::begin_write(pool, &app_id).await?;
    sqlx::query(
        r#"INSERT INTO environment_env (environment_id, name, value, updated_at, source) VALUES (?, ?, ?, ?, '')
           ON CONFLICT (environment_id, name) DO UPDATE SET value = excluded.value,
           updated_at = excluded.updated_at, source = ''"#,
    )
    .bind(environment_id)
    .bind(name)
    .bind(value)
    .bind(now_iso())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM env_secret WHERE owner_kind = 'environment' AND owner_id = ? AND name = ?",
    )
    .bind(environment_id)
    .bind(name)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Store a runner-provisioned override, never overwriting: an existing row
/// wins and the caller reuses it. Returns whether this call inserted the row.
pub async fn insert_env_override_provisioned(
    pool: &SqlitePool,
    environment_id: &str,
    name: &str,
    value: &str,
    source: EnvSource,
) -> Result<bool, WriteRefusal> {
    let app_id = crate::db::env::environment_project(pool, environment_id)
        .await
        .map_err(WriteRefusal::Sql)?;
    let mut tx = fence::begin_write(pool, &app_id).await?;
    let done = sqlx::query(
        "INSERT INTO environment_env (environment_id, name, value, updated_at, source) \
         VALUES (?, ?, ?, ?, ?) ON CONFLICT (environment_id, name) DO NOTHING",
    )
    .bind(environment_id)
    .bind(name)
    .bind(value)
    .bind(now_iso())
    .bind(source.as_str())
    .execute(&mut *tx)
    .await?;
    // Same name-exclusivity as the app's rows: a sealed override under the
    // provisioned name is cleared in this transaction, never left beside its
    // plaintext twin.
    sqlx::query(
        "DELETE FROM env_secret WHERE owner_kind = 'environment' AND owner_id = ? AND name = ?",
    )
    .bind(environment_id)
    .bind(name)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(done.rows_affected() == 1)
}

/// Overwrite an override with a provisioned value (token rotation).
pub async fn set_env_override_provisioned(
    pool: &SqlitePool,
    environment_id: &str,
    name: &str,
    value: &str,
    source: EnvSource,
) -> Result<(), WriteRefusal> {
    let app_id = crate::db::env::environment_project(pool, environment_id)
        .await
        .map_err(WriteRefusal::Sql)?;
    let mut tx = fence::begin_write(pool, &app_id).await?;
    sqlx::query(
        r#"INSERT INTO environment_env (environment_id, name, value, updated_at, source) VALUES (?, ?, ?, ?, ?)
           ON CONFLICT (environment_id, name) DO UPDATE SET value = excluded.value,
           updated_at = excluded.updated_at, source = excluded.source"#,
    )
    .bind(environment_id)
    .bind(name)
    .bind(value)
    .bind(now_iso())
    .bind(source.as_str())
    .execute(&mut *tx)
    .await?;
    // Rotation takes the name back from any sealed twin, like the app rows.
    sqlx::query(
        "DELETE FROM env_secret WHERE owner_kind = 'environment' AND owner_id = ? AND name = ?",
    )
    .bind(environment_id)
    .bind(name)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn delete_env_override(
    pool: &SqlitePool,
    environment_id: &str,
    name: &str,
) -> Result<(), WriteRefusal> {
    let app_id = crate::db::env::environment_project(pool, environment_id)
        .await
        .map_err(WriteRefusal::Sql)?;
    let mut tx = fence::begin_write(pool, &app_id).await?;
    // Delete clears both rows, like every other env writer.
    sqlx::query("DELETE FROM environment_env WHERE environment_id = ? AND name = ?")
        .bind(environment_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DELETE FROM env_secret WHERE owner_kind = 'environment' AND owner_id = ? AND name = ?",
    )
    .bind(environment_id)
    .bind(name)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Test-only: production reads go through the sealed-aware
/// `service::env::environment_worker_settings_resolved`.
///
/// The environment's own overrides — the Worker-vars merge input (stack spec
/// §4.2: previews never inherit production credentials). Unfiltered, like
/// `db::env::worker_settings`: reserved names are refused loudly by the
/// merge, never dropped here. The app's rows never enter: a preview sees
/// only what an operator set explicitly on it (plus its own provisioned
/// rows below). The filters are the runner-provisioned override rows,
/// which are per-fleet, never inherited: the token and admission-name
/// rows (as in `worker_settings`). The auto-provisioned
/// `BETTER_AUTH_SECRET` is minted per environment (`ensure_auth_secret`),
/// so each preview's own override rides the merge like any override.
#[cfg(test)]
pub async fn environment_worker_settings(
    pool: &SqlitePool,
    _app_id: &str,
    environment_id: &str,
) -> sqlx::Result<Vec<(String, String)>> {
    let mut merged = std::collections::BTreeMap::new();
    for row in list_env_override(pool, environment_id).await? {
        if row.source.is_runner_owned() {
            continue;
        }
        merged.insert(row.name, row.value);
    }
    Ok(merged.into_iter().collect())
}

/// Test-only pin of the raw merge: production reads go through the
/// sealed-aware `environment_tenant_env_resolved` in `service::env`.
#[cfg(test)]
/// The environment's own overrides — what the fleet, the build and the
/// release command see (stack spec §4.2: previews never inherit production
/// credentials or data). The app's rows never enter: a preview sees only
/// what an operator set explicitly on it. Reserved names are filtered
/// exactly as `db::tenant_env` does, overrides included, and provisioned
/// rows never reach process env. Worker `vars` come from
/// [`environment_worker_settings`] instead.
pub async fn environment_tenant_env(
    pool: &SqlitePool,
    _app_id: &str,
    environment_id: &str,
) -> Vec<(String, String)> {
    let mut merged = std::collections::BTreeMap::new();
    for row in list_env_override(pool, environment_id)
        .await
        .unwrap_or_default()
    {
        if row.source.is_provisioned() {
            continue;
        }
        if crate::db::env::env_reserved(&row.name) {
            tracing::warn!(
                environment_id,
                name = %row.name,
                "tenant env reserved; skipping environment override"
            );
            continue;
        }
        merged.insert(row.name, row.value);
    }
    merged.into_iter().collect()
}

/// Re-point an environment's bucket after an app rename (the prefix is
/// `envs/<slug>/<label>`, so it moves with the slug).
/// Record the Wrangler config (JSON) a preview deploy uploaded. Unconditional:
/// a deploy with no config file clears the row, so a later config removal
/// cannot resurrect stale bindings.
pub async fn set_environment_deployed_config(
    pool: &SqlitePool,
    id: &str,
    config: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE environment SET deployed_config = ?, updated_at = ? WHERE id = ?")
        .bind(config)
        .bind(now_iso())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_environment_bucket(pool: &SqlitePool, id: &str, bucket: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE environment SET fleet_bucket = ?, updated_at = ? WHERE id = ?")
        .bind(bucket)
        .bind(now_iso())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect;
    use crate::models::new_id;

    async fn seed(pool: &SqlitePool) -> crate::models::App {
        let cfg = crate::config::config_for_tests();
        crate::db::create_app(
            pool,
            &cfg,
            crate::db::NewApp {
                name: "env-app",
                slug: "env-app",
                user_id: "local",
                subdomain: "env-app.localhost",
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app")
    }

    fn new<'a>(app_id: &'a str, label: &'a str, git_ref: &'a str) -> NewEnvironment<'a> {
        NewEnvironment {
            app_id,
            slug: "env-app",
            label,
            kind: EnvironmentKind::Branch,
            git_ref,
            created_by: "user_1",
            listen: 30010,
            internal: 30011,
        }
    }

    #[tokio::test]
    async fn environment_rows_isolate_production_columns() {
        let dir = std::env::temp_dir().join(format!("noite-env-db-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        let pool = connect(&url).await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = seed(&pool).await;
        let env = create_environment(&pool, &cfg, new(&app.id, "feature", "refs/heads/feat"))
            .await
            .expect("create environment");
        assert_eq!(env.app_slug, "env-app");
        assert_eq!(env.kind, EnvironmentKind::Branch);
        assert_eq!(
            env.fleet_bucket,
            format!("s3://{}/envs/env-app/feature", cfg.s3_bucket)
        );
        // A live environment deploy never writes the app's own columns.
        mark_environment_deployed(&pool, &env.id, "abc1234")
            .await
            .unwrap();
        let fresh = get_environment(&pool, &env.id).await.unwrap().unwrap();
        assert_eq!(fresh.last_deploy_sha.as_deref(), Some("abc1234"));
        assert_eq!(fresh.status, AppStatus::Running);
        let app_after = crate::db::get_app(&pool, &app.id).await.unwrap().unwrap();
        assert_eq!(app_after.last_deploy_sha, None);
        // Lookups: by label, by ref, by route (host shape).
        assert!(get_environment_by_label(&pool, &app.id, "feature")
            .await
            .unwrap()
            .is_some());
        assert!(get_environment_by_ref(&pool, &app.id, "refs/heads/feat")
            .await
            .unwrap()
            .is_some());
        let route = environment_route(&pool, "env-app", "feature")
            .await
            .unwrap()
            .expect("route");
        assert_eq!(route.listen_port, Some(30010));
        assert!(!route.public);
        assert_eq!(list_environment_routes(&pool).await.unwrap().len(), 1);
        assert_eq!(count_environments(&pool).await.unwrap(), 1);
        assert_eq!(count_environments_for_app(&pool, &app.id).await.unwrap(), 1);
        // Same label twice is refused by the unique index.
        assert!(
            create_environment(&pool, &cfg, new(&app.id, "feature", "refs/heads/other"))
                .await
                .is_err()
        );
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed boot teardown (`crate::transfer::env_teardown`) leaves its retired
    /// `kind='workspace'` row behind for the next boot: the schema still
    /// accepts the value, so upgraded installs carry such rows. Every model
    /// read must skip it rather than fail to decode it, while the teardown's
    /// delete-by-id path keeps working.
    #[tokio::test]
    async fn legacy_workspace_rows_are_invisible_to_model_reads() {
        let pool = connect("sqlite::memory:").await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = seed(&pool).await;
        let live = create_environment(&pool, &cfg, new(&app.id, "feature", "refs/heads/feat"))
            .await
            .expect("live environment");
        let legacy_id = new_id();
        let ts = crate::models::now_iso();
        sqlx::query(
            r#"INSERT INTO environment (
                 id, app_id, label, kind, git_ref, created_by, fleet_bucket,
                 listen_port, internal_port, desired_state, created_at, updated_at
               ) VALUES (?, ?, 'wip', 'workspace', 'refs/previews/user/wip', 'user_1',
                         ?, 30020, 30021, 'running', ?, ?)"#,
        )
        .bind(&legacy_id)
        .bind(&app.id)
        .bind(cfg.envs_uri("env-app", "wip"))
        .bind(&ts)
        .bind(&ts)
        .execute(&pool)
        .await
        .expect("retired workspace row");

        // Model reads answer (they used to fail decoding the row) and skip it.
        assert!(get_environment(&pool, &legacy_id).await.unwrap().is_none());
        let listed = list_environments(&pool, &app.id).await.unwrap();
        assert_eq!(
            listed.iter().map(|env| env.id.as_str()).collect::<Vec<_>>(),
            vec![live.id.as_str()]
        );
        let all = list_all_environments(&pool).await.unwrap();
        assert_eq!(
            all.iter().map(|env| env.id.as_str()).collect::<Vec<_>>(),
            vec![live.id.as_str()]
        );
        assert!(
            get_environment_by_ref(&pool, &app.id, "refs/previews/user/wip")
                .await
                .unwrap()
                .is_none()
        );
        // The edge never learns a legacy row's host.
        assert!(environment_route(&pool, "env-app", "wip")
            .await
            .unwrap()
            .is_none());
        let routes = list_environment_routes(&pool).await.unwrap();
        assert_eq!(
            routes
                .iter()
                .map(|route| route.label.as_str())
                .collect::<Vec<_>>(),
            vec!["feature"]
        );

        // The retirement path deletes the row by id, without decoding it.
        delete_environment_row(&pool, &legacy_id).await.unwrap();
        let (remaining,): (i64,) = sqlx::query_as("SELECT count(*) FROM environment WHERE id = ?")
            .bind(&legacy_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0);
        pool.close().await;
    }

    /// A branch deleted and immediately re-created while its old row is still
    /// being torn down leaves two rows on one `git_ref`; the deploy side must
    /// resolve the newest (the live one), deterministically, never the dying
    /// row whose prefix is being emptied.
    #[tokio::test]
    async fn by_ref_resolves_the_newest_row() {
        let pool = connect("sqlite::memory:").await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = seed(&pool).await;
        let dying = create_environment(&pool, &cfg, new(&app.id, "gone", "refs/heads/gone"))
            .await
            .expect("dying row");
        // Pin the old row's timestamp instead of racing the millisecond clock.
        sqlx::query("UPDATE environment SET created_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&dying.id)
            .execute(&pool)
            .await
            .unwrap();
        let mut fresh = new(&app.id, "gone-2", "refs/heads/gone");
        fresh.listen = 30012;
        fresh.internal = 30013;
        let live = create_environment(&pool, &cfg, fresh)
            .await
            .expect("re-created row");

        let found = get_environment_by_ref(&pool, &app.id, "refs/heads/gone")
            .await
            .unwrap()
            .expect("lookup");
        assert_eq!(found.id, live.id, "the newest row is the live one");
        // Deterministic on a repeat, not just ordered by insertion luck.
        assert_eq!(
            get_environment_by_ref(&pool, &app.id, "refs/heads/gone")
                .await
                .unwrap()
                .unwrap()
                .id,
            live.id
        );
        pool.close().await;
    }

    /// stack spec §4.2: a preview never inherits production credentials or
    /// config — the fleet, the build and the release command see only the
    /// preview's own overrides. The app rows below exist to prove they stay
    /// out.
    #[tokio::test]
    async fn previews_see_only_their_own_overrides() {
        let pool = connect("sqlite::memory:").await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = seed(&pool).await;
        crate::db::set_env(&pool, &app.id, "SHARED", "app")
            .await
            .unwrap();
        crate::db::set_env(&pool, &app.id, "ONLY_APP", "yes")
            .await
            .unwrap();
        crate::db::set_env(&pool, &app.id, "SECRET_TOKEN", "prod-secret")
            .await
            .unwrap();
        let env = create_environment(&pool, &cfg, new(&app.id, "staging", "refs/heads/staging"))
            .await
            .expect("env");
        set_env_override(&pool, &env.id, "SHARED", "env")
            .await
            .unwrap();
        set_env_override(&pool, &env.id, "ONLY_ENV", "here")
            .await
            .unwrap();
        // Reserved names never reach a fleet, override or not.
        set_env_override(&pool, &env.id, "RUNNER_TOKEN", "nope")
            .await
            .unwrap();
        let vars = environment_tenant_env(&pool, &app.id, &env.id).await;
        assert_eq!(
            vars,
            vec![
                ("ONLY_ENV".to_string(), "here".to_string()),
                ("SHARED".to_string(), "env".to_string()),
            ]
        );
        assert_eq!(list_env_override(&pool, &env.id).await.unwrap().len(), 3);
        delete_env_override(&pool, &env.id, "ONLY_ENV")
            .await
            .unwrap();
        assert_eq!(list_env_override(&pool, &env.id).await.unwrap().len(), 2);
        // Deleting the environment takes its overrides with it.
        delete_environment_row(&pool, &env.id).await.unwrap();
        assert!(list_env_override(&pool, &env.id).await.unwrap().is_empty());
    }

    /// stack spec §4.2: Worker vars come only from the preview's own overrides —
    /// the app's rows (production secrets included) never enter the merge.
    #[tokio::test]
    async fn worker_settings_see_only_preview_overrides() {
        let pool = connect("sqlite::memory:").await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = seed(&pool).await;
        crate::db::set_env(&pool, &app.id, "SHARED", "app")
            .await
            .unwrap();
        crate::db::set_env(&pool, &app.id, "SECRET_TOKEN", "prod-secret")
            .await
            .unwrap();
        let env = create_environment(&pool, &cfg, new(&app.id, "staging", "refs/heads/staging"))
            .await
            .expect("env");
        set_env_override(&pool, &env.id, "SHARED", "env")
            .await
            .unwrap();
        // Process-reserved names pass through to the merge here.
        set_env_override(&pool, &env.id, "BETTER_AUTH_SECRET", "s3cret")
            .await
            .unwrap();
        assert_eq!(
            environment_worker_settings(&pool, &app.id, &env.id)
                .await
                .unwrap(),
            vec![
                ("BETTER_AUTH_SECRET".to_string(), "s3cret".to_string()),
                ("SHARED".to_string(), "env".to_string()),
            ]
        );
    }

    /// Provisioned rows route by marker: the per-fleet provisioned
    /// overrides stay out of both merges (the runner-owned merge injects
    /// the token, the controller render the admission name), the app's
    /// rows are never inherited (the preview mints its own auth override,
    /// which rides the merge), and only user-written preview overrides flow
    /// through.
    #[tokio::test]
    async fn provisioned_override_rows_route_by_source_marker() {
        let pool = connect("sqlite::memory:").await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = seed(&pool).await;
        crate::db::insert_provisioned(
            &pool,
            &app.id,
            "BETTER_AUTH_SECRET",
            "minted",
            EnvSource::AuthDefault,
        )
        .await
        .unwrap();
        crate::db::set_env(&pool, &app.id, "SHARED", "app")
            .await
            .unwrap();
        let env = create_environment(&pool, &cfg, new(&app.id, "staging", "refs/heads/staging"))
            .await
            .expect("env");
        assert!(insert_env_override_provisioned(
            &pool,
            &env.id,
            "__VOID_PROXY_TOKEN",
            "tok",
            EnvSource::VoidProxyToken,
        )
        .await
        .unwrap());
        assert!(insert_env_override_provisioned(
            &pool,
            &env.id,
            "__VOID_SANDBOX_ADMISSION_NAME",
            "admission",
            EnvSource::VoidSandboxAdmission,
        )
        .await
        .unwrap());
        set_env_override(&pool, &env.id, "MODEL", "x")
            .await
            .unwrap();
        // Second insert loses: the fleet keeps its first token.
        assert!(!insert_env_override_provisioned(
            &pool,
            &env.id,
            "__VOID_PROXY_TOKEN",
            "other",
            EnvSource::VoidProxyToken,
        )
        .await
        .unwrap());

        // The app's rows never enter either merge — only the preview's own
        // overrides do.
        assert_eq!(
            environment_worker_settings(&pool, &app.id, &env.id)
                .await
                .unwrap(),
            vec![("MODEL".to_string(), "x".to_string()),]
        );

        // The preview's own provisioned auth row rides the merge.
        assert!(insert_env_override_provisioned(
            &pool,
            &env.id,
            "BETTER_AUTH_SECRET",
            "env-mint",
            EnvSource::AuthDefault,
        )
        .await
        .unwrap());
        assert_eq!(
            environment_worker_settings(&pool, &app.id, &env.id)
                .await
                .unwrap(),
            vec![
                ("BETTER_AUTH_SECRET".to_string(), "env-mint".to_string()),
                ("MODEL".to_string(), "x".to_string()),
            ]
        );
        assert_eq!(
            environment_tenant_env(&pool, &app.id, &env.id).await,
            vec![("MODEL".to_string(), "x".to_string()),]
        );
        assert_eq!(
            get_env_override(&pool, &env.id, "__VOID_PROXY_TOKEN")
                .await
                .unwrap()
                .unwrap()
                .value,
            "tok"
        );
        // Token, admission name, MODEL and the preview's own auth row.
        assert_eq!(list_env_override(&pool, &env.id).await.unwrap().len(), 4);
    }

    /// A stop racing an environment status flip wins, while a deploy's sha
    /// still records — the preview mirror of the app rule.
    #[tokio::test]
    async fn environment_status_flips_only_while_wanted() {
        let pool = connect("sqlite::memory:").await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = seed(&pool).await;
        let env = create_environment(&pool, &cfg, new(&app.id, "feature", "refs/heads/feat"))
            .await
            .expect("env");
        mark_environment_deployed(&pool, &env.id, "abc1234")
            .await
            .expect("deployed");
        let fresh = get_environment(&pool, &env.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(fresh.status, AppStatus::Running);
        assert_eq!(fresh.last_deploy_sha.as_deref(), Some("abc1234"));
        // A stop in the window: a later deploy's sha still records, but the
        // status never flips back.
        sqlx::query(
            "UPDATE environment SET desired_state = 'stopped', status = 'deploying' WHERE id = ?",
        )
        .bind(&env.id)
        .execute(&pool)
        .await
        .expect("stop");
        mark_environment_deployed(&pool, &env.id, "def5678")
            .await
            .expect("stopped deploy");
        let flipped =
            write_environment_status(&pool, &env.id, AppStatus::Running, None, WriteGuard::Wanted)
                .await
                .expect("stopped flip");
        assert!(
            !flipped.is_applied(),
            "a stop in the window wins over running"
        );
        let fresh = get_environment(&pool, &env.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(fresh.status, AppStatus::Deploying);
        assert_eq!(fresh.last_deploy_sha.as_deref(), Some("def5678"));
    }
    /// The auto-seed stamp starts absent on a fresh row and stamps once.
    #[tokio::test]
    async fn seed_stamp_starts_absent_and_stamps_once() {
        let dir = std::env::temp_dir().join(format!("noite-seed-stamp-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        let pool = connect(&url).await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = seed(&pool).await;
        let env = create_environment(&pool, &cfg, new(&app.id, "feature", "refs/heads/feat"))
            .await
            .expect("create environment");
        assert_eq!(
            get_environment(&pool, &env.id)
                .await
                .expect("read back")
                .expect("row")
                .seeded_at,
            None
        );
        mark_environment_seeded(&pool, &env.id)
            .await
            .expect("stamp");
        let stamped = get_environment(&pool, &env.id)
            .await
            .expect("read back")
            .expect("row")
            .seeded_at
            .expect("stamped");
        assert!(!stamped.is_empty(), "the stamp is a timestamp");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A preview's metadata delete (its row plus its sealed overrides) is a
    /// fenced writer, like every other row the export reads: under a live hold
    /// it refuses and removes nothing, so a preview cannot be deleted beneath
    /// a certified fence. Resume releases the barrier and the same call drops
    /// the row and the sealed values together.
    #[tokio::test]
    async fn preview_delete_refuses_under_a_live_fence() {
        let dir = std::env::temp_dir().join(format!("noite-env-fence-del-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        let pool = connect(&url).await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = seed(&pool).await;
        let env = create_environment(&pool, &cfg, new(&app.id, "staging", "refs/heads/staging"))
            .await
            .expect("env");
        crate::db::set_sealed_env(
            &pool,
            crate::db::SecretOwner::Environment,
            &env.id,
            "TOKEN",
            &[0u8; 12],
            &[1, 2, 3],
        )
        .await
        .expect("seal override");
        let _ = crate::db::fence::begin(&pool, &app.id, "f1", "k1", "svc")
            .await
            .expect("begin");
        assert!(
            crate::db::fence::mark_quiesced(&pool, &app.id, "f1", "stopped")
                .await
                .unwrap()
                .is_some()
        );

        let refusal = delete_environment_row(&pool, &env.id)
            .await
            .expect_err("fenced preview delete must refuse");
        assert_eq!(
            refusal.fenced().map(|row| row.state.as_str()),
            Some("quiesced"),
            "typed fence refusal: {refusal}"
        );
        assert!(
            get_environment(&pool, &env.id).await.unwrap().is_some(),
            "the refused delete removed the row"
        );
        assert_eq!(
            crate::db::list_sealed_env(&pool, crate::db::SecretOwner::Environment, &env.id)
                .await
                .unwrap()
                .len(),
            1,
            "the refused delete removed the sealed overrides"
        );

        assert!(crate::db::fence::begin_resume(&pool, &app.id, "f1")
            .await
            .unwrap());
        assert!(
            crate::db::fence::finish_resume(&pool, &app.id, "f1", "active", "running")
                .await
                .unwrap()
        );
        delete_environment_row(&pool, &env.id).await.unwrap();
        assert!(get_environment(&pool, &env.id).await.unwrap().is_none());
        assert!(
            crate::db::list_sealed_env(&pool, crate::db::SecretOwner::Environment, &env.id)
                .await
                .unwrap()
                .is_empty()
        );
        // A second teardown run is a clean no-op.
        delete_environment_row(&pool, &env.id).await.unwrap();
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
