//! Authoritative per-project D1 byte meter (stack spec §4.4/§4.7).
//!
//! A bounded background tick asks Cello 0.3.9's signed operator read
//! (`cello d1 size DATABASE --json --bucket …`) for every distinct D1
//! database the *serving* deployment configures, and stores one complete
//! project sample. `GET /v2/usage` serves that sample as the `d1_bytes`
//! gauge; it never measures on the request path.
//!
//! Contract:
//! - **Explicit zero only.** Cello's `materialized:false` is the only zero a
//!   sample may carry (the bucket holds neither the cell's ownership record
//!   nor an LTX object, so the database was never created). A measured
//!   database is positive (an empty SQLite file is its 4 KiB schema page);
//!   `materialized:true` with zero bytes is a failed read, never zero.
//! - **Failure is unknown.** A missing fleet (the app is asleep — sampling
//!   must not wake it), a refused command, a timeout, a malformed answer, a
//!   partial inventory, or a byte overflow omits the whole new sample. The
//!   previous complete sample stays until a newer complete one lands.
//! - **A sample belongs to one serving revision.** The plan hashes the
//!   project's bucket plus its configured database identities and config
//!   bytes. If the serving config changes while the subprocesses run (a
//!   deploy, a rollback, a binding edit), the new sample is dropped: the feed
//!   only serves a stored sample whose revision still equals the app's
//!   current one.
//! - **No locks across I/O.** Credentials are issued once per project and
//!   reused for its databases; the SQLite write is one short upsert after all
//!   measurements finish. No transaction or fleet lock spans a subprocess.
//! - **Bounded.** At most [`MAX_PROJECTS_PER_TICK`] least-recently-sampled
//!   projects, [`MAX_DATABASES_PER_PROJECT`] distinct databases, and a
//!   [`TICK_BUDGET`] wall-clock budget per tick; each Cello call has
//!   [`SIZE_TIMEOUT`]. A project cut off mid-inventory is omitted, never
//!   published partially.
//!
//! Sampling uses the same scoped store credentials as the deploy/data plane
//! ([`crate::host::s3::cello_cli_env_scoped`]); they travel only in the
//! child's environment, never argv, and no part of the environment, stderr or
//! stdout is stored or logged. The durable row carries only numbers and the
//! tenant's own database names.
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::bail;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::config::Config;
use crate::db;
use crate::host::{exec, s3, storage};
use crate::models::{new_id, now_iso, App, AppStatus, DesiredState};

/// Cello's wire version for `d1 size`. Anything else is unknown.
pub const D1_SIZE_VERSION: u8 = 1;
/// First sample after boot (fleets are still starting before this).
const FIRST_SAMPLE_DELAY: Duration = Duration::from_secs(120);
/// Steady-state cadence.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(600);
/// Projects measured per tick (least recently sampled first).
const MAX_PROJECTS_PER_TICK: usize = 8;
/// Distinct configured databases measured for one project. Past this the
/// project is omitted (a partial inventory must not read as a total).
const MAX_DATABASES_PER_PROJECT: usize = 16;
/// Wall-clock budget for one tick; a project that would start past it is
/// deferred to the next tick.
const TICK_BUDGET: Duration = Duration::from_secs(5 * 60);
/// One Cello call. Cello bounds `d1 size` at 60 s end to end, including a
/// cold-owner restore; this leaves the kill margin above it.
const SIZE_TIMEOUT: Duration = Duration::from_secs(75);

/// One distinct configured database, deduplicated by Cello's identity
/// (`database_id` when the config names one, else the database name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseRef {
    /// The name Cello's CLI places on argv.
    pub database: String,
    /// The stable cell identity the scope is derived from.
    pub identity: String,
}

/// What one tick will measure for one app. Pure metadata: built from the
/// app's trusted deployed config, never from a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SamplePlan {
    pub app_id: String,
    pub slug: String,
    /// `s3://bucket/prefix` the fleet lives under, from the app row.
    pub bucket: String,
    /// Hash of (bucket, configured identities, deployed config bytes).
    pub revision: String,
    /// Config bytes materialized for Cello, with a `name` stamped in.
    pub config: String,
    pub databases: Vec<DatabaseRef>,
}

/// One database's stored reading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbSample {
    pub database: String,
    pub identity: String,
    pub bytes: u64,
    /// `false` only for Cello's proven-never-materialized zero.
    pub materialized: bool,
}

/// One complete project sample, ready for the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSample {
    pub revision: String,
    pub bytes: i64,
    pub samples: Vec<DbSample>,
    pub sampled_at: String,
    pub window: String,
}

/// A stored gauge row, as `GET /v2/usage` reads it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StoredGauge {
    pub app_id: String,
    pub revision: String,
    pub bytes: i64,
    pub window: String,
    pub sampled_at: String,
}

/// Counts for the tick log. Deliberately carries no error text or
/// credentials: names, numbers and outcomes only.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    pub considered: usize,
    pub sampled: usize,
    pub omitted: usize,
    pub databases: usize,
}

impl TickReport {
    pub fn noteworthy(&self) -> bool {
        self.sampled > 0 || self.omitted > 0
    }
}

/// Whether this app is a serving project whose configured D1 databases may
/// be measured *without waking it*. Only an awake `running` fleet qualifies;
/// a sleeping, stopped, failed or mid-deploy app keeps its last durable
/// sample until it serves again.
pub fn serves(app: &App) -> bool {
    app.status == AppStatus::Running
        && app.desired() == DesiredState::Running
        && !app.is_asleep()
        && app.deployed_config.is_some()
}

/// Parse `d1_databases` from the app's deployed config into distinct
/// identities, sorted for a stable plan/revision. Malformed entries (a
/// non-string name or id, an option-shaped name) make the whole config
/// unusable: an inventory with an unknown member is not a total.
fn databases_of(config: &Value) -> Option<Vec<DatabaseRef>> {
    let Some(entries) = config.get("d1_databases") else {
        return Some(Vec::new());
    };
    let entries = entries.as_array()?;
    let mut by_identity: BTreeMap<String, DatabaseRef> = BTreeMap::new();
    for entry in entries {
        let map = entry.as_object()?;
        let name = map.get("database_name")?.as_str()?;
        if name.is_empty() || name.starts_with('-') {
            return None;
        }
        let identity = match map.get("database_id") {
            None => name.to_string(),
            Some(Value::String(id)) if !id.is_empty() => id.clone(),
            Some(_) => return None,
        };
        // Aliases of one identity are one database: measuring both would
        // double-count the same cell. Keep the lexicographically first name
        // so the argv is deterministic.
        by_identity
            .entry(identity.clone())
            .and_modify(|held| {
                if name < held.database.as_str() {
                    held.database = name.to_string();
                }
            })
            .or_insert_with(|| DatabaseRef {
                database: name.to_string(),
                identity,
            });
    }
    Some(by_identity.into_values().collect())
}

/// Stamp the app's slug as the top-level `name` when the recorded config
/// lacks one (Cello refuses a nameless project). A present name wins.
fn stamped_config(text: &str, slug: &str) -> Option<String> {
    let mut value: Value = storage::parse_wrangler(text).ok()?;
    let named = value
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty());
    if !named {
        value
            .as_object_mut()?
            .insert("name".to_string(), Value::String(slug.to_string()));
    }
    serde_json::to_string(&value).ok()
}

/// The part of a plan that must not change between listing the databases and
/// publishing their measurements. Also used by the feed to reject a stored
/// sample from an older serving revision.
fn revision(bucket: &str, databases: &[DatabaseRef], config: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bucket.as_bytes());
    hasher.update([0]);
    for database in databases {
        hasher.update(database.identity.as_bytes());
        hasher.update([0]);
        hasher.update(database.database.as_bytes());
        hasher.update([0]);
    }
    hasher.update(config.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn sorted(mut databases: Vec<DatabaseRef>) -> Vec<DatabaseRef> {
    databases.sort_by(|a, b| (&a.identity, &a.database).cmp(&(&b.identity, &b.database)));
    databases
}

/// Build the measurement plan for one app, or `None` when the app is not a
/// serving D1 project (asleep/stopped/config-less/empty/over the cap).
pub fn plan_for(app: &App) -> Option<SamplePlan> {
    if !serves(app) {
        return None;
    }
    let config_text = app.deployed_config.as_deref()?;
    let config = storage::parse_wrangler(config_text).ok()?;
    let databases = databases_of(&config)?;
    if databases.is_empty() || databases.len() > MAX_DATABASES_PER_PROJECT {
        return None;
    }
    let databases = sorted(databases);
    let config = stamped_config(config_text, &app.slug)?;
    let revision = revision(&app.fleet_bucket, &databases, &config);
    Some(SamplePlan {
        app_id: app.id.clone(),
        slug: app.slug.clone(),
        bucket: app.fleet_bucket.clone(),
        revision,
        config,
        databases,
    })
}

/// The revision the feed compares a stored sample against: the current
/// serving config's plan revision, independent of whether the app is awake
/// (a sleeping project's bytes still count, and its last complete sample is
/// still valid while its config is unchanged).
pub fn current_revision(app: &App) -> Option<String> {
    let config_text = app.deployed_config.as_deref()?;
    let config = storage::parse_wrangler(config_text).ok()?;
    let databases = databases_of(&config)?;
    if databases.is_empty() {
        return None;
    }
    let databases = sorted(databases);
    let config = stamped_config(config_text, &app.slug)?;
    Some(revision(&app.fleet_bucket, &databases, &config))
}

/// The one answer shape `cello d1 size --json` prints.
#[derive(Debug, Deserialize)]
struct SizeAnswer {
    version: u8,
    bytes: u64,
    materialized: bool,
}

/// Interpret one size answer. Every failure is unknown (`Err`), never zero.
fn parse_size(stdout: &[u8]) -> anyhow::Result<(u64, bool)> {
    // The parse error text is deliberately discarded: serde can echo an
    // unexpected value (e.g. a credential a hostile fake prints) and this
    // error reaches the tick log.
    let answer: SizeAnswer =
        serde_json::from_slice(stdout).map_err(|_| anyhow::anyhow!("malformed d1-size answer"))?;
    if answer.version != D1_SIZE_VERSION {
        bail!("unexpected d1-size version {}", answer.version);
    }
    if answer.materialized {
        if answer.bytes == 0 {
            // An empty SQLite file still carries its schema page. Zero from a
            // materialized database is a failed metadata read, not a quota
            // answer.
            bail!("materialized database measured zero bytes");
        }
        Ok((answer.bytes, true))
    } else if answer.bytes == 0 {
        // The only explicit zero: Cello proved neither an ownership record
        // nor an LTX object exists, without waking the never-claimed cell.
        Ok((0, false))
    } else {
        bail!("never-materialized database reported bytes");
    }
}

/// Measure one plan. The config directory is private to this call; the
/// scoped credential set is issued once and reused for every database.
async fn measure(
    cfg: &Config,
    pool: &SqlitePool,
    app: &App,
    plan: &SamplePlan,
    deadline: Instant,
) -> anyhow::Result<ProjectSample> {
    let dir = exec::work_root(cfg)
        .join("d1-usage")
        .join(format!("{}-{}", plan.slug, new_id()));
    let outcome = measure_in_dir(cfg, pool, app, plan, &dir, deadline).await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    outcome
}

async fn measure_in_dir(
    cfg: &Config,
    pool: &SqlitePool,
    app: &App,
    plan: &SamplePlan,
    dir: &Path,
    deadline: Instant,
) -> anyhow::Result<ProjectSample> {
    tokio::fs::create_dir_all(dir).await?;
    tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await?;
    tokio::fs::write(dir.join("wrangler.json"), plan.config.as_bytes()).await?;

    // One issuance per project: a scoped key cannot name another prefix, and
    // the child sees it only in its environment.
    let env_owned =
        s3::cello_cli_env_scoped(pool, cfg, storage::TargetStore { app, env: None }).await?;
    let env: Vec<(&str, &str)> = env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let mut samples = Vec::with_capacity(plan.databases.len());
    let mut total: i64 = 0;
    for database in &plan.databases {
        if Instant::now() >= deadline {
            bail!("tick budget exhausted");
        }
        let args = [
            "d1",
            "size",
            database.database.as_str(),
            "--json",
            "--bucket",
            plan.bucket.as_str(),
        ];
        let output =
            exec::run_cmd_output(&cfg.cello_bin, &args, Some(dir), &env, SIZE_TIMEOUT).await?;
        if !output.status.success() {
            // No stderr/stdout in the error or the log: a hostile fake or a
            // future CLI must not be able to write a credential into them.
            tracing::warn!(
                project = %plan.slug,
                database = %database.database,
                exit = ?output.status.code(),
                "d1 size failed; omitting the project sample"
            );
            bail!("d1 size failed");
        }
        let (bytes, materialized) = parse_size(&output.stdout)?;
        let bytes = i64::try_from(bytes).map_err(|_| anyhow::anyhow!("d1 size overflows i64"))?;
        total = total
            .checked_add(bytes)
            .ok_or_else(|| anyhow::anyhow!("d1 size total overflows i64"))?;
        samples.push(DbSample {
            database: database.database.clone(),
            identity: database.identity.clone(),
            bytes: bytes as u64,
            materialized,
        });
    }
    Ok(ProjectSample {
        revision: plan.revision.clone(),
        bytes: total,
        samples,
        sampled_at: now_iso(),
        window: chrono::Utc::now().format("%Y-%m-%dT%H:00:00Z").to_string(),
    })
}

/// Measure one app and publish the sample only if its serving revision is
/// still the plan's after all subprocesses have finished. `Ok(None)` means a
/// config/state change superseded the sample; the stored row is untouched.
async fn sample_one(
    cfg: &Config,
    pool: &SqlitePool,
    app: &App,
    plan: &SamplePlan,
    deadline: Instant,
) -> anyhow::Result<Option<ProjectSample>> {
    let sample = measure(cfg, pool, app, plan, deadline).await?;
    let Some(current) = db::get_app(pool, &app.id).await? else {
        return Ok(None);
    };
    match plan_for(&current) {
        Some(current) if current.revision == plan.revision => Ok(Some(sample)),
        _ => Ok(None),
    }
}

/// Store one complete sample. One upsert, no surrounding transaction: the
/// feed either sees the previous complete row or this one.
async fn store(pool: &SqlitePool, sample: &ProjectSample, app_id: &str) -> anyhow::Result<()> {
    let samples = serde_json::to_string(&sample.samples)?;
    sqlx::query(
        "INSERT INTO d1_usage \
         (app_id, revision, bytes, databases, samples, window, sampled_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET \
         revision = excluded.revision, bytes = excluded.bytes, \
         databases = excluded.databases, samples = excluded.samples, \
         window = excluded.window, sampled_at = excluded.sampled_at",
    )
    .bind(app_id)
    .bind(&sample.revision)
    .bind(sample.bytes)
    .bind(sample.samples.len() as i64)
    .bind(samples)
    .bind(&sample.window)
    .bind(&sample.sampled_at)
    .execute(pool)
    .await?;
    Ok(())
}

async fn last_sampled(pool: &SqlitePool) -> HashMap<String, String> {
    match sqlx::query_as::<_, (String, String)>("SELECT app_id, sampled_at FROM d1_usage")
        .fetch_all(pool)
        .await
    {
        Ok(rows) => rows.into_iter().collect(),
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "d1 usage sampled-at read failed");
            HashMap::new()
        }
    }
}

/// One bounded measurement pass. Least-recently-sampled serving projects go
/// first, so a fleet larger than [`MAX_PROJECTS_PER_TICK`] still rotates.
pub async fn sample_tick(pool: &SqlitePool, cfg: &Config) -> TickReport {
    let deadline = Instant::now() + TICK_BUDGET;
    let apps = match db::list_apps(pool).await {
        Ok(apps) => apps,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "d1 usage app read failed");
            return TickReport::default();
        }
    };
    let last = last_sampled(pool).await;
    let mut candidates: Vec<App> = apps
        .into_iter()
        .filter(|app| plan_for(app).is_some())
        .collect();
    candidates.sort_by(|a, b| {
        (last.get(&a.id).map(String::as_str).unwrap_or(""), &a.id)
            .cmp(&(last.get(&b.id).map(String::as_str).unwrap_or(""), &b.id))
    });
    let mut report = TickReport::default();
    for app in candidates.into_iter().take(MAX_PROJECTS_PER_TICK) {
        if Instant::now() >= deadline {
            break;
        }
        let Some(plan) = plan_for(&app) else {
            continue;
        };
        report.considered += 1;
        match sample_one(cfg, pool, &app, &plan, deadline).await {
            Ok(Some(sample)) => match store(pool, &sample, &app.id).await {
                Ok(()) => {
                    report.sampled += 1;
                    report.databases += sample.samples.len();
                }
                Err(error) => {
                    tracing::warn!(project = %app.slug, error = %format!("{error:#}"), "d1 usage store failed");
                    report.omitted += 1;
                }
            },
            Ok(None) => {
                report.omitted += 1;
            }
            Err(error) => {
                tracing::warn!(project = %app.slug, error = %format!("{error:#}"), "d1 usage sample failed; keeping the previous row");
                report.omitted += 1;
            }
        }
    }
    report
}

/// The stored gauge for one project, or every project. Feed-only read; a
/// failed read serves no `d1_bytes` records (unknown), never zero.
pub async fn stored_gauges(pool: &SqlitePool, app_id: Option<&str>) -> Vec<StoredGauge> {
    let result =
        match app_id {
            Some(id) => sqlx::query_as::<_, StoredGauge>(
                "SELECT app_id, revision, bytes, window, sampled_at FROM d1_usage WHERE app_id = ?",
            )
            .bind(id)
            .fetch_all(pool)
            .await,
            None => {
                sqlx::query_as::<_, StoredGauge>(
                    "SELECT app_id, revision, bytes, window, sampled_at FROM d1_usage",
                )
                .fetch_all(pool)
                .await
            }
        };
    match result {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "d1 usage gauge read failed");
            Vec::new()
        }
    }
}

/// Background cadence: first sample after fleets have settled, then every
/// [`SAMPLE_INTERVAL`]. Exits with the process (like the other schedulers).
pub async fn run_scheduler(pool: SqlitePool, cfg: std::sync::Arc<Config>) {
    tokio::time::sleep(FIRST_SAMPLE_DELAY).await;
    loop {
        let report = sample_tick(&pool, &cfg).await;
        if report.noteworthy() {
            tracing::info!(
                considered = report.considered,
                sampled = report.sampled,
                omitted = report.omitted,
                databases = report.databases,
                "sampled d1 usage"
            );
        }
        tokio::time::sleep(SAMPLE_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::new_id;

    fn app_with(config: &str, bucket: &str) -> App {
        App {
            id: new_id(),
            slug: "metered".into(),
            name: "Metered".into(),
            user_id: "local".into(),
            status: AppStatus::Running,
            subdomain: "metered.localhost".into(),
            git_prefix: "metered".into(),
            fleet_bucket: bucket.into(),
            listen_port: None,
            internal_port: None,
            last_deploy_sha: None,
            last_error: None,
            desired_state: DesiredState::Running,
            created_at: now_iso(),
            updated_at: now_iso(),
            asleep_since: None,
            woke_at: None,
            deployed_config: Some(config.to_string()),
            import_source: None,
            last_sync_sha: None,
            imported: false,
            fleet_hold: None,
            auto_deploy: crate::models::AutoDeploy::Eligible,
        }
    }

    #[test]
    fn identities_are_deduplicated_and_aliases_measured_once() {
        let config = r#"{
          "name": "m",
          "d1_databases": [
            {"binding": "A", "database_name": "alpha", "database_id": "id-1"},
            {"binding": "B", "database_name": "beta",  "database_id": "id-1"},
            {"binding": "C", "database_name": "alpha", "database_id": "id-1"},
            {"binding": "D", "database_name": "gamma"}
          ]
        }"#;
        let value: Value = serde_json::from_str(config).unwrap();
        let found = databases_of(&value).expect("valid inventory");
        assert_eq!(
            found,
            vec![
                DatabaseRef {
                    database: "gamma".into(),
                    identity: "gamma".into()
                },
                DatabaseRef {
                    database: "alpha".into(),
                    identity: "id-1".into()
                }
            ]
        );
    }

    #[test]
    fn malformed_inventory_is_unknown_not_partial() {
        for config in [
            r#"{"d1_databases": [{"database_name": ""}]}"#,
            r#"{"d1_databases": [{"database_name": "-bad"}]}"#,
            r#"{"d1_databases": [{"database_name": "d", "database_id": 3}]}"#,
            r#"{"d1_databases": {"database_name": "d"}}"#,
        ] {
            let value: Value = serde_json::from_str(config).unwrap();
            assert!(databases_of(&value).is_none(), "{config}");
        }
        assert_eq!(
            databases_of(&serde_json::json!({"d1_databases": []})),
            Some(Vec::new())
        );
        assert_eq!(databases_of(&serde_json::json!({})), Some(Vec::new()));
    }

    #[test]
    fn explicit_zero_only_for_never_materialized() {
        assert_eq!(
            parse_size(br#"{"version":1,"bytes":0,"materialized":false}"#).unwrap(),
            (0, false)
        );
        // A measured database is positive; zero is a failed read.
        assert!(parse_size(br#"{"version":1,"bytes":0,"materialized":true}"#).is_err());
        // A never-materialized database cannot report bytes.
        assert!(parse_size(br#"{"version":1,"bytes":4096,"materialized":false}"#).is_err());
        // Unknown wire versions and malformed JSON are unknown.
        assert!(parse_size(br#"{"version":2,"bytes":4096,"materialized":true}"#).is_err());
        assert!(parse_size(b"4096 bytes").is_err());
        assert!(parse_size(br#"{"version":1,"bytes":4096}"#).is_err());
    }

    #[test]
    fn revision_changes_with_config_and_identity_set() {
        let config = r#"{"name":"m","d1_databases":[{"database_name":"d"}]}"#;
        let app = app_with(config, "s3://noite/fleets/metered");
        let base = plan_for(&app).expect("plan");
        let mut moved = app.clone();
        moved.fleet_bucket = "s3://noite/fleets/other".into();
        let relocated = plan_for(&moved).expect("plan");
        assert_ne!(base.revision, relocated.revision);
        let mut grown = app.clone();
        grown.deployed_config = Some(
            r#"{"name":"m","d1_databases":[{"database_name":"d"},{"database_name":"e"}]}"#.into(),
        );
        let wider = plan_for(&grown).expect("plan");
        assert_ne!(base.revision, wider.revision);
    }

    #[test]
    fn sleeping_or_stopped_apps_are_never_planned() {
        let config = r#"{"name":"m","d1_databases":[{"database_name":"d"}]}"#;
        let mut app = app_with(config, "s3://noite/fleets/metered");
        app.asleep_since = Some(now_iso());
        app.status = AppStatus::Sleeping;
        assert!(plan_for(&app).is_none());
        assert!(
            current_revision(&app).is_some(),
            "a sleeping app keeps its revision"
        );
        let mut stopped = app_with(config, "s3://noite/fleets/metered");
        stopped.desired_state = DesiredState::Stopped;
        assert!(plan_for(&stopped).is_none());
        let mut busy = app_with(config, "s3://noite/fleets/metered");
        busy.status = AppStatus::Deploying;
        assert!(plan_for(&busy).is_none());
    }

    #[test]
    fn config_past_the_database_cap_is_omitted() {
        let mut entries = Vec::new();
        for i in 0..=MAX_DATABASES_PER_PROJECT {
            entries.push(format!(r#"{{"database_name":"d{i}"}}"#));
        }
        let config = format!(r#"{{"name":"m","d1_databases":[{}]}}"#, entries.join(","));
        let app = app_with(&config, "s3://noite/fleets/metered");
        assert!(plan_for(&app).is_none());
    }
}
