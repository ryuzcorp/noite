//! SQLite data layer.
//!
//! `connect` owns the pool, the per-connection metrics ATTACH, and schema
//! application; the queries live in cohesive submodules (apps, deploys,
//! metrics, errors, events, env, credentials, compaction). The public API is
//! re-exported here so call sites keep reading `db::list_apps`.

use anyhow::Context;
use sqlx::sqlite::{SqliteConnection, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::schema_version;

pub mod alloc;
mod apps;
mod compaction;
mod credentials;

pub(crate) use credentials::{mutate_fence, TRANSFER_CLEANUP_LEASE_SECS};
mod deploys;
mod domain_cf;
pub mod embargo;
mod env;
pub mod environments;
mod errors;
mod events;
pub mod fence;
mod ingest_keys;
mod instance_setting;
pub mod intent;
pub mod labels;
pub mod log_journal;
mod metrics;
pub mod traffic;
pub mod traffic_visit;
mod void_cohost;

#[cfg(test)]
pub use apps::clear_app_purges;
#[cfg(test)]
pub use apps::create_app_with_pending_and_state;
pub use apps::{
    add_domain, advance_month_used, app_ids, clear_app_purges_for_app, count_apps_for_user,
    create_app, create_app_initial, create_app_with_pending, current_month_window, delete_app,
    delete_create_pending, domain_claim, finish_app_import, get_app, get_app_by_domain,
    get_app_by_slug, get_app_limit, get_browser_telemetry, get_create_pending, get_project_edge,
    get_project_state, insert_look_token, last_edge_minute, last_edge_minutes,
    list_active_look_tokens, list_all_apps, list_app_domains, list_app_limits, list_apps,
    list_browser_telemetry, list_domains_for, list_project_edges, list_project_states,
    mark_look_tokens_used, patch_app_desired, patch_app_desired_guarded, pending_purges,
    purge_app_ids, rebind_local_subdomains, record_edge_minutes, remove_domain, rename_app,
    rename_app_name, rename_app_slug, set_app_asleep, set_app_awake, set_app_import_source,
    set_app_limit, set_browser_telemetry, set_deployed_config, set_last_sync_sha, set_project_edge,
    set_project_retention, set_project_state, set_project_state_guarded, verified_domain_owner,
    verify_domain, write_app_status, NewApp, NewCreatePending, NewLimits, VerifyOutcome,
    PROJECT_STATES,
};

pub use apps::NewWriteEmbargo;

pub use compaction::{
    bump_metric_version, delete_compactions_for, delete_compactions_for_slug, get_compacted_hours,
    get_metric_version, mark_hour_compacted, prune_compactions,
};
pub use credentials::{
    all_operator_tokens, all_scoped_credential_handles, claim_transfer_cleanup,
    delete_scoped_credential, get_operator_token, insert_operator_token, insert_scoped_credential,
    live_scoped_credential, live_scoped_credentials, mark_app_scoped_credentials_revoking,
    mark_scoped_credential_revoking, mark_transfer_revoking_if_stale,
    operator_token_scopes_for_app, orphan_operator_token_scopes, orphan_scoped_credentials,
    reap_stale_transfer_cleanups, release_transfer_cleanup, remove_app_operator_token_rows,
    remove_operator_token_row, revoking_scoped_credentials, scoped_credential,
    scoped_credential_handle_exists, scoped_credentials_for_prefix,
    stale_live_transfer_credentials, touch_scoped_credential, transfer_cleanup_claimed,
    NewScopedCredential, ScopedCredential, ScopedCredentialState,
};
pub use deploys::{
    auto_deploy_rows, close_orphaned_deploy, fail_stuck_deploys, get_deploy, get_deploy_log,
    get_success_branch_deploy, get_success_deploy, latest_deploy_status,
    latest_deploy_status_for_env, list_deploys, list_deploys_lean, mark_deploy_cancelled,
    mark_deploy_live, queue_deploy, record_workload_identity, set_deploy_build_stage_ms,
    upsert_deploy, StalledDeploy,
};
pub use domain_cf::{
    delete_cf_for_app, get_cf, list_cf_for_app, rivals_cf, set_cf_status, take_cf, upsert_cf,
    DomainCf,
};
#[cfg(test)]
pub use env::delete_sealed_env;
pub(crate) use env::env_reserved;
pub(crate) use env::insert_secret_name;
pub use env::{
    delete_env, delete_sealed_for_owner, get_env, insert_provisioned, list_env, list_sealed_env,
    set_env, set_provisioned, set_sealed_env, tenant_env, worker_settings, SealedEnv, SecretOwner,
};
/// Test-only: production reads go through the sealed-aware `*_resolved`
/// variants in `service::env`; only tests still call the raw merge.
#[cfg(test)]
pub use environments::environment_worker_settings;
pub use environments::{
    count_environments, count_environments_for_app, create_environment, delete_env_override,
    delete_environment_row, environment_route, get_env_override, get_environment,
    get_environment_by_label, get_environment_by_ref, insert_env_override_provisioned,
    list_all_environments, list_env_override, list_environment_labels, list_environment_routes,
    list_environments, set_env_override, set_env_override_provisioned, set_environment_asleep,
    set_environment_awake, set_environment_bucket, set_environment_deployed_config,
    set_environment_public, write_environment_status, EnvironmentRoute, NewEnvironment,
};
pub use errors::{
    add_error_hour, count_browser_issues, count_error_issues, error_issue_exists, get_error_issue,
    insert_error_event, list_error_events, list_error_hours, list_error_issues, prune_error_events,
    prune_errors, refresh_error_issue_count, set_error_hour, set_error_status, upsert_error_issue,
    ErrorRequest, NewErrorEvent,
};
pub use events::{
    get_app_user_props, inc_app_insight, insert_app_event, list_app_channels, list_app_events,
    list_app_events_after, list_app_insights, max_app_event_rowid, set_app_insight,
    upsert_app_user_props,
};
pub use ingest_keys::{app_for_project, get_or_create_ingest_key, rotate_ingest_key};
pub use instance_setting::{
    ensure_identity, get_setting, set_setting, TELEMETRY_ENABLED, TELEMETRY_LAST_SENT_AT,
    UPDATE_CHECK_ENABLED, UPDATE_CHECK_LAST_AT, UPDATE_CHECK_RESULT,
};
pub use metrics::{
    app_hour_lat, backfill_log_bytes, backfill_trace_request, beacon_budget_hit,
    clear_telemetry_replay_if, client_subject, delete_app_telemetry, delete_environment_telemetry,
    delete_metric_watermarks_for, delete_metric_watermarks_for_slug, fleet_failures_last_hour,
    get_app_hour, get_metric_watermarks, get_telemetry_replay, last_request_us, list_app_logs,
    list_app_metrics, list_hour_breakdown, meter_app_log_window, project_subject, prune_app_hours,
    prune_app_logs, record_fleet_failure, record_hour_dims, replace_app_hour, replace_app_hour_lat,
    replace_app_logs, set_metric_watermarks, set_telemetry_replay, AccessTrace, AppHourValues,
    DimKind,
};
#[cfg(test)]
pub(crate) use metrics::{count_app_telemetry_rows, count_slug_mark_rows, seed_app_telemetry_rows};
pub use void_cohost::{delete_environment_hashes, get_cohost_hash, set_cohost_hash};

/// Columns every `app`-row query selects, in struct order.
pub(super) const APP_COLS: &str = r#"id, slug, name, user_id, status, subdomain, git_prefix, fleet_bucket,
                  listen_port, internal_port, last_deploy_sha, last_error, desired_state,
                  created_at, updated_at, asleep_since, woke_at, deployed_config, import_source,
                  last_sync_sha, (import_source IS NOT NULL) AS imported"#;

/// Columns every error-issue query selects, in struct order. `regressed` is
/// derived on read: the flag only means something for an `open` issue, so a
/// row that somehow carries it on any other status reads as `false` instead
/// of leaking a state no writer produces (ROTH-6).
pub(super) const ISSUE_COLS: &str = "fingerprint, kind, message, culprit, handler, source, count, \
     first_seen_us, last_seen_us, first_sha, last_sha, status, \
     CASE WHEN status = 'open' THEN regressed ELSE 0 END AS regressed, status_at_us";

pub async fn connect(database_url: &str) -> anyhow::Result<SqlitePool> {
    schema_version::check_existing(database_url).await?;
    if let Some(path) = database_url
        .strip_prefix("sqlite:")
        .map(|s| s.split('?').next().unwrap_or(s))
    {
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent).ok();
        }
    }
    // High-churn telemetry lives in metrics.sqlite, ATTACHed as `metrics`
    // (spec T4.1): every pooled connection attaches it, so all queries below
    // can name `metrics.*` on any connection.
    let metrics_path = std::sync::Arc::new(metrics_db_path(database_url));
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        // Deploy log streaming writes constantly while reads serve the UI;
        // without a busy timeout every writer collision fails immediately.
        .after_connect(move |conn: &mut SqliteConnection, _| {
            let metrics_path = metrics_path.clone();
            Box::pin(async move {
                sqlx::query("PRAGMA busy_timeout = 5000;")
                    .execute(&mut *conn)
                    .await?;
                attach_metrics!(conn, &metrics_path);
                Ok::<_, sqlx::Error>(())
            })
        })
        .connect(database_url)
        .await
        .with_context(|| format!("connect {database_url}"))?;
    // WAL persists on the file: readers never block writers after first boot.
    sqlx::query("PRAGMA journal_mode = WAL;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&pool)
        .await?;
    // One idempotent file (embedded at compile time) is the whole schema.
    // Pre-0.3 releases are refused before any mutating statement; 0.3.0 is
    // a clean break with no upgrade path, and every stamp from 300 on runs
    // its ordered forward step first (see `migrate.rs`). The apply takes an
    // acquired connection with no open transaction — never `pool.begin()` —
    // so the steps can manage their own transactions and pragma state; the
    // schema apply itself is idempotent (`CREATE ... IF NOT EXISTS`) and
    // the stamp lands last, so a crash re-runs whatever did not finish.
    let mut conn = pool.acquire().await?;
    schema_version::apply(
        &mut conn,
        include_str!("../../schema.sql"),
        schema_version::SCHEMA_VERSION,
    )
    .await?;
    Ok(pool)
}

/// Every post-`schema.sql` DDL source the boot applies, in dependency order.
/// `ensure_boot_schema` executes exactly this list (then the code-only
/// heal); the guard test parses exactly this list. Add new schema here —
/// nowhere else — so boot coverage cannot be forgotten by omission.
pub fn boot_schema_sql() -> Vec<&'static str> {
    vec![
        include_str!("../../schema.targets.sql"),
        include_str!("../../schema.source.sql"),
        include_str!("../../schema.sandbox.sql"),
        include_str!("../../schema.reconcile.sql"),
        include_str!("../../schema.github.sql"),
        include_str!("../../schema.void.sql"),
        include_str!("../../schema.replay.sql"),
        crate::workflows::WORKFLOW_SCHEMA,
        crate::git::mirror::MIRROR_SCHEMA,
    ]
}

/// Every table the runner owns that `schema.sql` does not create, applied
/// once at boot (and only there): request paths, the admin socket and
/// background workers all run after this returns, so none of them creates
/// tables lazily. Idempotent (`CREATE ... IF NOT EXISTS` plus the
/// shape-healing probes), so re-running it on an existing database with rows
/// is a no-op. Test harnesses call this instead of the individual schema
/// functions, so a test cannot pass on a schema the boot does not create.
pub async fn ensure_boot_schema(pool: &SqlitePool) -> sqlx::Result<()> {
    for ddl in boot_schema_sql() {
        sqlx::raw_sql(ddl).execute(pool).await?;
    }
    // Steps that need code, not just DDL: the 308-shape heal probes the
    // live tables, so it runs after the CREATEs above.
    let mut conn = pool.acquire().await?;
    crate::migrate::heal_void_cas_gc_schema(&mut conn).await?;
    Ok(())
}

/// Sibling file holding the high-churn telemetry tables (`metrics.sqlite`
/// next to the live database). `:memory:` for in-memory URLs (tests), where
/// each connection attaches its own scratch database.
pub fn metrics_db_path(database_url: &str) -> String {
    if let Some(rest) = database_url.strip_prefix("sqlite:") {
        let path = rest.split('?').next().unwrap_or(rest);
        if !path.is_empty() && path != ":memory:" {
            let dir = std::path::Path::new(path)
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_default();
            return dir.join("metrics.sqlite").to_string_lossy().into_owned();
        }
    }
    ":memory:".to_string()
}

/// Telemetry tables this build no longer writes or reads: the old minute
/// buckets, the access-log analytics and the hourly span stats. Dropped,
/// idempotently, whenever `metrics.sqlite` is attached — an upgraded install
/// still carries them, and `schema.metrics.sql` only ever creates.
pub(crate) const DEAD_METRICS_TABLES: &str = "\
     DROP TABLE IF EXISTS metrics.app_metric; \
     DROP TABLE IF EXISTS metrics.app_device_stat; \
     DROP TABLE IF EXISTS metrics.app_path_stat; \
     DROP TABLE IF EXISTS metrics.app_ref_stat; \
     DROP TABLE IF EXISTS metrics.app_span_stat";

/// Attach the sibling metrics database and apply the telemetry schema
/// (`schema.metrics.sql`, embedded at compile time) on one connection.
/// Idempotent and run on every connection, so any query can name `metrics.*`.
///
/// A macro rather than an async fn: the pool's `after_connect` hook must be
/// generic over the connection lifetime, and a nested async fn borrowing
/// `&mut SqliteConnection` is not "general enough" for the `Executor` bound.
macro_rules! attach_metrics {
    ($conn:expr, $metrics_path:expr) => {{
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ATTACH DATABASE '{}' AS metrics",
            $metrics_path.replace('\'', "''")
        )))
        .execute(&mut *$conn)
        .await?;
        sqlx::query("PRAGMA metrics.journal_mode=WAL")
            .execute(&mut *$conn)
            .await?;
        // One script, like `schema_version::apply` for the main schema,
        // instead of a hand-rolled `split(';')`.
        sqlx::Executor::execute(
            &mut *$conn,
            sqlx::raw_sql(include_str!("../../schema.metrics.sql")),
        )
        .await?;
        // Telemetry tables this build no longer writes or reads. An upgraded
        // install still carries them (`schema.metrics.sql` only creates, it
        // never drops), so drop them here; their pages join SQLite's freelist
        // and later metrics writes reuse them. Fully qualified on
        // purpose: a bare `DROP TABLE` resolves against the main database
        // first (`telemetry_survives_a_reconnect` covers that regression).
        sqlx::Executor::execute(&mut *$conn, sqlx::raw_sql($crate::db::DEAD_METRICS_TABLES))
            .await?;
    }};
}
pub(crate) use attach_metrics;

/// Consistent copy of the runner database, written by `VACUUM INTO` next to
/// the live file (inside the same volume, so `make backup` picks it up with
/// the volume tar). One copy per run: the caller removes the previous one.
pub fn snapshot_path(cfg: &crate::config::Config) -> std::path::PathBuf {
    let live = local_db_path(cfg).unwrap_or_else(|| std::path::PathBuf::from("/data/noite.sqlite"));
    let dir = live
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    dir.join("noite-snapshot.sqlite")
}

/// Local path of the live database, parsed from `database_url`
/// (`sqlite:{path}?mode=rwc`). None when the URL is not a file path.
pub fn local_db_path(cfg: &crate::config::Config) -> Option<std::path::PathBuf> {
    let stripped = cfg.database_url.strip_prefix("sqlite:")?;
    let path = stripped.split('?').next().unwrap_or(stripped);
    if path.is_empty() {
        return None;
    }
    Some(std::path::PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::new_id;

    /// The metrics schema is applied on every pooled connection. A dropped
    /// index (a crash between a rebuild commit and its index) must come back
    /// on the next boot, or every dashboard read and ingest write scans the
    /// table forever.
    #[tokio::test]
    async fn a_missing_telemetry_index_is_recreated_on_boot() {
        let dir = std::env::temp_dir().join(format!("noite-db-index-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        let pool = connect(&url).await.expect("boot");
        sqlx::query("DROP INDEX metrics.idx_app_log_app_ts")
            .execute(&pool)
            .await
            .expect("simulate the crash window");
        pool.close().await;
        let pool = connect(&url).await.expect("reboot");
        let found: Option<String> = sqlx::query_scalar(
            "SELECT name FROM metrics.sqlite_master WHERE type = 'index' AND name = 'idx_app_log_app_ts'",
        )
        .fetch_optional(&pool)
        .await
        .expect("index lookup");
        assert_eq!(found.as_deref(), Some("idx_app_log_app_ts"));
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Boot applies schema.sql on every connect, with metrics.sqlite
    /// attached. A bare `DROP TABLE` there once fell through to the attached
    /// database and wiped the metric history and ingest watermark on every
    /// restart; a reboot must leave telemetry alone.
    #[tokio::test]
    async fn telemetry_survives_a_reconnect() {
        let dir = std::env::temp_dir().join(format!("noite-db-reconnect-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        {
            let pool = connect(&url).await.expect("first boot");
            let mut hour_tx = pool.begin().await.expect("tx");
            replace_app_hour(
                &mut hour_tx,
                "a",
                "",
                "2026-09-30T12:00:00Z",
                &AppHourValues {
                    requests: 7,
                    errors: 1,
                    p50_ms: 5,
                    p95_ms: 20,
                    mem_max_bytes: 4096,
                    mem_sum_bytes: 6144,
                    mem_samples: 3,
                    last_request_us: 1_790_000_000_000_000,
                    cpu_ms: 12,
                },
            )
            .await
            .expect("hour");
            hour_tx.commit().await.expect("commit");
            set_metric_watermarks(&pool, &[("test".to_string(), 42)])
                .await
                .expect("watermark");
            pool.close().await;
        }
        let pool = connect(&url).await.expect("second boot");
        let marks = get_metric_watermarks(&pool)
            .await
            .expect("watermarks readable");
        assert_eq!(marks.get("test"), Some(&42));
        let rows = list_app_metrics(&pool, "a", "", "2026-09-30T00:00:00Z")
            .await
            .expect("metrics readable");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].requests, 7);
        assert_eq!(
            (rows[0].memory_max_bytes, rows[0].memory_avg_bytes),
            (4096, 2048),
            "the mean is derived from the stored (sum, count) pair"
        );
        let last = last_request_us(&pool, "a", "")
            .await
            .expect("last request readable");
        assert_eq!(last, Some(1_790_000_000_000_000));
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An install upgraded from the old telemetry pipeline still carries its
    /// old metrics tables: attaching the database must drop them (the new
    /// schema only creates) and leave the live counters alone.
    #[tokio::test]
    async fn an_upgrade_drops_the_dead_telemetry_tables() {
        let dir = std::env::temp_dir().join(format!("noite-db-upgrade-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        {
            // The old install's metrics.sqlite: the dead tables with a row.
            let metrics_path = metrics_db_path(&url);
            let old = sqlx::SqlitePool::connect(&format!("sqlite:{metrics_path}?mode=rwc"))
                .await
                .expect("old metrics db");
            for table in [
                "app_metric",
                "app_device_stat",
                "app_path_stat",
                "app_ref_stat",
                "app_span_stat",
            ] {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "CREATE TABLE {table} (app_id TEXT NOT NULL, environment_id TEXT NOT NULL DEFAULT '')"
                )))
                .execute(&old)
                .await
                .expect("old table");
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {table} (app_id) VALUES ('a')"
                )))
                .execute(&old)
                .await
                .expect("old row");
            }
            old.close().await;
        }
        let pool = connect(&url).await.expect("boot");
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM metrics.sqlite_master WHERE type = 'table' ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .expect("table list");
        for dead in [
            "app_metric",
            "app_device_stat",
            "app_path_stat",
            "app_ref_stat",
            "app_span_stat",
        ] {
            assert!(
                !tables.iter().any(|t| t == dead),
                "{dead} must be dropped on attach: {tables:?}"
            );
        }
        for kept in [
            "app_hour",
            "app_hour_dim",
            "app_log",
            "metric_watermark",
            "app_error_issue",
        ] {
            assert!(
                tables.iter().any(|t| t == kept),
                "{kept} must survive the upgrade: {tables:?}"
            );
        }
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_sits_beside_the_database() {
        let _env = crate::config::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cfg = crate::config::Config::from_env().expect("config");
        cfg.database_url = "sqlite:/data/noite.sqlite?mode=rwc".into();
        assert_eq!(
            snapshot_path(&cfg),
            std::path::PathBuf::from("/data/noite-snapshot.sqlite")
        );
    }

    /// Every table the schema sources declare must exist after a fresh boot:
    /// beta.25 shipped a route whose first request found its table missing
    /// because only that route created it. This parses the same DDL the
    /// boot applies (plus the inline replay tables, which live in queries
    /// rather than a schema file) and asserts each one in `sqlite_master` —
    /// a new table without boot coverage fails here, not in prod.
    #[tokio::test]
    async fn boot_schema_creates_every_declared_table() {
        fn table_names(ddl: &str) -> Vec<String> {
            let mut names = Vec::new();
            let mut rest = ddl;
            while let Some(start) = rest.find("CREATE TABLE") {
                rest = &rest[start + "CREATE TABLE".len()..];
                let mut after = rest.trim_start();
                after = after
                    .strip_prefix("IF NOT EXISTS")
                    .map(str::trim_start)
                    .unwrap_or(after);
                let name: String = after
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                // A prose mention (`CREATE TABLE` in a comment) has no
                // name here; real DDL always does.
                if !name.is_empty() {
                    names.push(name);
                }
            }
            names
        }

        let dir = std::env::temp_dir().join(format!("noite-db-bootschema-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        let pool = connect(&url).await.expect("boot");
        ensure_boot_schema(&pool).await.expect("boot schema");
        // `schema.sql` rides along with `connect`; the rest is exactly what
        // the boot executes — one list, so the two cannot drift apart.
        let mut expected = table_names(include_str!("../../schema.sql"));
        for ddl in boot_schema_sql() {
            expected.extend(table_names(ddl));
        }
        assert!(!expected.is_empty(), "the schemas declare tables");
        let tables: Vec<String> =
            sqlx::query_scalar("SELECT name FROM main.sqlite_master WHERE type = 'table'")
                .fetch_all(&pool)
                .await
                .expect("table list");
        for name in &expected {
            assert!(tables.contains(name), "boot creates table {name}");
        }
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
