//! Per-project retention sweep (stack spec §4.7): the idle-project
//! counterpart of the create-time snapshot keep and the write-time log ring.
//!
//! The metrics tick only touches live fleets, so a project that set its own
//! `log_retention_days` or `backups_keep` through `PUT …/limits` and then
//! went idle would keep its old rows and extra dumps until it served traffic
//! again. This sweep walks every project that holds a `project_retention`
//! row — live or idle — and deletes per-project data past its own policy:
//! logs, error rows and hourly rollups older than the project's days, and
//! snapshot dumps past its keep count per database. Projects without
//! overrides are already at the platform defaults (the tick's global prune
//! plus the create-time keep), so the sweep skips them.

use sqlx::SqlitePool;

use crate::config::Config;

/// Sweep every project holding retention overrides. Best-effort per project:
/// one project's store failure warns and the sweep moves on, so a slow
/// bucket never blocks the tick. Returns `(log_rows, snapshot_rows)` pruned.
pub async fn retention_sweep(pool: &SqlitePool, cfg: &Config) -> (u64, u64) {
    let apps: Vec<(String, Option<i64>, Option<i64>)> = match sqlx::query_as(
        "SELECT app_id, log_retention_days, backups_keep FROM project_retention",
    )
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "retention sweep: override read failed");
            return (0, 0);
        }
    };
    let mut logs = 0u64;
    let mut snapshots = 0u64;
    for (app_id, days, keep) in apps {
        let retention = crate::service::limits::Retention {
            log_retention_days: days,
            backups_keep: keep,
        };
        let days = retention
            .log_retention_days
            .filter(|v| (1..=365).contains(v))
            .unwrap_or(cfg.telemetry_retention_days)
            .max(1);
        let (l, s) = sweep_one(pool, cfg, &app_id, days, retention).await;
        logs += l;
        snapshots += s;
    }
    if logs > 0 || snapshots > 0 {
        tracing::info!(
            log_rows = logs,
            snapshot_rows = snapshots,
            "retention sweep pruned"
        );
    }
    (logs, snapshots)
}

/// Prune one project's rows past its day cutoff and its dumps past its keep
/// count. A store failure on one table warns and still runs the rest: a
/// missing bucket must not pin old database rows.
async fn sweep_one(
    pool: &SqlitePool,
    cfg: &Config,
    app_id: &str,
    days: i64,
    retention: crate::service::limits::Retention,
) -> (u64, u64) {
    let mut logs = 0u64;
    let cutoff_us = crate::telemetry::metrics::now_us() - days * 86_400_000_000;
    let cutoff_hour = (chrono::Utc::now() - chrono::Duration::days(days))
        .format("%Y-%m-%dT%H:00:00Z")
        .to_string();
    // Keep table names literal; no SQL identifiers come from the request.
    macro_rules! prune {
        ($table:literal, $column:literal, $cutoff:expr) => {
            match sqlx::query(concat!(
                "DELETE FROM ",
                $table,
                " WHERE app_id = ? AND ",
                $column,
                " < ?"
            ))
            .bind(app_id)
            .bind($cutoff)
            .execute(pool)
            .await
            {
                Ok(done) => logs += done.rows_affected(),
                Err(e) => tracing::warn!(error = %format!("{e:#}"), app_id, table = $table, "retention sweep: prune failed"),
            }
        };
    }
    let cutoff_day = cutoff_us.div_euclid(86_400_000_000);
    prune!("metrics.app_log", "ts_us", cutoff_us);
    prune!("metrics.app_log_journal", "ts_us", cutoff_us);
    prune!("metrics.app_5xx_minute", "minute_us", cutoff_us);
    prune!("metrics.app_error_event", "ts_us", cutoff_us);
    prune!("metrics.app_error_issue", "last_seen_us", cutoff_us);
    prune!("metrics.app_hour", "bucket_hour", &cutoff_hour);
    prune!("metrics.app_hour_lat", "bucket_hour", &cutoff_hour);
    prune!("metrics.app_hour_dim", "bucket_hour", &cutoff_hour);
    prune!("metrics.app_error_hour", "bucket_hour", &cutoff_hour);
    prune!("metrics.app_log_bytes_hour", "bucket_hour", &cutoff_hour);
    prune!("metrics.traffic_hour_status", "bucket_hour", &cutoff_hour);
    prune!("metrics.traffic_path_hour", "bucket_hour", &cutoff_hour);
    prune!("metrics.traffic_pageview_hour", "bucket_hour", &cutoff_hour);
    prune!("metrics.traffic_visitor", "day", cutoff_day);
    prune!("metrics.traffic_visitor_counter", "day", cutoff_day);
    prune!("metrics.traffic_visit_hour", "bucket_hour", &cutoff_hour);
    prune!("metrics.traffic_visit_key", "bucket_hour", &cutoff_hour);
    // Survivors' issue counts re-derive from the retained hour buckets, like
    // the global error prune: a pruned lifetime count never outlives the
    // series it was derived from.
    if let Err(e) = sqlx::query(
        "UPDATE metrics.app_error_issue SET count = COALESCE( \
           (SELECT SUM(h.n) FROM metrics.app_error_hour h \
            WHERE h.app_id = app_error_issue.app_id \
              AND h.environment_id = app_error_issue.environment_id \
              AND h.fingerprint = app_error_issue.fingerprint), 0) \
         WHERE app_id = ?",
    )
    .bind(app_id)
    .execute(pool)
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), app_id, "retention sweep: issue recount failed");
    }
    let snapshots = sweep_snapshots(pool, cfg, app_id, retention).await;
    (logs, snapshots)
}

/// Delete one project's dumps past its keep count, oldest first, per
/// database. Object deletes are best-effort (a failure warns and the row
/// still goes: the next project wipe owns the whole prefix), row deletes
/// are exact. `None` keep means the platform default.
async fn sweep_snapshots(
    pool: &SqlitePool,
    cfg: &Config,
    app_id: &str,
    retention: crate::service::limits::Retention,
) -> u64 {
    let keep = crate::service::limits::effective_backups_keep_for(retention);
    let databases: Vec<String> = match sqlx::query_scalar(
        "SELECT DISTINCT database FROM d1_snapshot WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), app_id, "retention sweep: snapshot list failed");
            return 0;
        }
    };
    let mut pruned = 0u64;
    for database in databases {
        let stale: Vec<(String, String)> = match sqlx::query_as(
            "SELECT id, store_key FROM d1_snapshot WHERE app_id = ? AND database = ? \
             ORDER BY created_at DESC, id DESC LIMIT -1 OFFSET ?",
        )
        .bind(app_id)
        .bind(&database)
        .bind(keep)
        .fetch_all(pool)
        .await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), app_id, "retention sweep: stale lookup failed");
                continue;
            }
        };
        for (id, store_key) in stale {
            if let Err(e) = crate::host::s3::s3_delete_key(cfg, &store_key).await {
                tracing::warn!(error = %format!("{e:#}"), app_id, snapshot = %id, "retention sweep: object delete failed");
            }
            match sqlx::query("DELETE FROM d1_snapshot WHERE id = ? AND app_id = ?")
                .bind(&id)
                .bind(app_id)
                .execute(pool)
                .await
            {
                Ok(done) => pruned += done.rows_affected(),
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), app_id, "retention sweep: row delete failed")
                }
            }
        }
    }
    pruned
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db;
    use crate::models::now_iso;

    async fn memory_pool() -> SqlitePool {
        let pool = db::connect("sqlite::memory:").await.expect("memory db");
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS project_retention (app_id TEXT PRIMARY KEY NOT NULL, \
             log_retention_days INTEGER, backups_keep INTEGER, updated_at TEXT NOT NULL)",
        )
        .execute(&pool)
        .await
        .expect("retention table");
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS d1_snapshot (id TEXT PRIMARY KEY NOT NULL, app_id TEXT NOT NULL, \
             database TEXT NOT NULL, store_key TEXT NOT NULL, note TEXT NOT NULL DEFAULT '', \
             created_at TEXT NOT NULL, size_bytes INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&pool)
        .await
        .expect("snapshot table");
        pool
    }

    #[tokio::test]
    async fn sweep_skips_projects_without_overrides() {
        let pool = memory_pool().await;
        let cfg = crate::config::config_for_tests();
        assert_eq!(retention_sweep(&pool, &cfg).await, (0, 0));
    }

    #[tokio::test]
    async fn sweep_enforces_backups_keep_without_new_snapshots() {
        let pool = memory_pool().await;
        let mut cfg = crate::config::config_for_tests();
        // An unreachable bucket: object deletes fail, rows still go.
        cfg.s3_endpoint = "http://127.0.0.1:9".into();
        cfg.s3_public_endpoint = "http://127.0.0.1:9".into();
        db::create_app(
            &pool,
            &crate::config::config_for_tests(),
            db::NewApp {
                name: "app1",
                slug: "app1",
                user_id: "local",
                subdomain: "app1.localhost",
                listen: 30000,
                internal: 30001,
            },
        )
        .await
        .expect("seed app");
        let app_id: String = sqlx::query_scalar("SELECT id FROM app WHERE slug = 'app1'")
            .fetch_one(&pool)
            .await
            .expect("app id");
        sqlx::query(
            "INSERT INTO project_retention (app_id, log_retention_days, backups_keep, updated_at) \
             VALUES (?, NULL, 1, ?)",
        )
        .bind(&app_id)
        .bind(now_iso())
        .execute(&pool)
        .await
        .expect("retention row");
        for (id, ts) in [
            ("old", "2026-12-01T00:00:00Z"),
            ("new", "2026-12-09T00:00:00Z"),
        ] {
            sqlx::query(
                "INSERT INTO d1_snapshot (id, app_id, database, store_key, created_at) \
                 VALUES (?, ?, 'db', ?, ?)",
            )
            .bind(id)
            .bind(&app_id)
            .bind(format!("backups/app1/d1/db/{id}.sql"))
            .bind(ts)
            .execute(&pool)
            .await
            .expect("snapshot row");
        }
        let (_, snapshots) = retention_sweep(&pool, &cfg).await;
        assert_eq!(
            snapshots, 1,
            "the lowered keep prunes without a new snapshot"
        );
        let left: Vec<String> = sqlx::query_scalar("SELECT id FROM d1_snapshot WHERE app_id = ?")
            .bind(&app_id)
            .fetch_all(&pool)
            .await
            .expect("leftovers");
        assert_eq!(left, vec!["new".to_string()]);
    }
}
