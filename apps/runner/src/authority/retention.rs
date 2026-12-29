//! Deletes what nobody needs any more: dead grants, old audit rows and old
//! request counts.
//!
//! Every grant reader filters on live rows, so a missing grant refuses
//! exactly like an expired one, and the audit listing shows its rows
//! without a label. The sweep works in short transactions and can stop at
//! any point; a pass that finds nothing writes nothing, so it never wakes
//! the snapshotter. It does not `VACUUM`: freed pages are reused, and the
//! snapshot is written compact anyway.

use std::time::Duration;

use sqlx::SqlitePool;

/// How long a dead grant stays, far from any request still using it.
const DEAD_GRANT_GRACE_SECS: i64 = 24 * 3600;

/// How long audit rows stay.
const AUDIT_KEEP_DAYS: i64 = 90;

/// How long routine machine rows stay: successful `usage.read` rows, and
/// successful mints of read-only project grants. They are the bulk of the
/// table and name no change anyone made.
const AUDIT_ROUTINE_KEEP_DAYS: i64 = 7;

/// How long per-minute request counts stay in the usage feed.
const REQUEST_MINUTES_KEEP_DAYS: i64 = 90;

/// Rows per delete, so no transaction holds the write lock for long.
const SWEEP_BATCH_ROWS: i64 = 5_000;

/// The sweep runs at boot and then this often.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(3_600);

/// Run one pass. A failure warns; the next pass tries again.
pub async fn retention_sweep(pool: &SqlitePool) {
    for (what, swept) in [
        ("dead grants", sweep_grants(pool).await),
        ("audit rows", sweep_audit(pool).await),
        ("request minutes", sweep_request_minutes(pool).await),
    ] {
        match swept {
            Ok(0) => {}
            Ok(rows) => tracing::info!(what, rows, "retention sweep"),
            Err(e) => tracing::warn!(what, error = %format!("{e:#}"), "retention sweep failed"),
        }
    }
}

/// The timestamp `age` ago, in the format every table stores.
fn cutoff(age: chrono::Duration) -> String {
    (chrono::Utc::now() - age)
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// Delete dead grants with the rows that name them. Those rows go
/// explicitly: the pool does not turn on `foreign_keys` everywhere.
async fn sweep_grants(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let cutoff = cutoff(chrono::Duration::seconds(DEAD_GRANT_GRACE_SECS));
    let mut deleted = 0u64;
    loop {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM `grant` WHERE revoked_at < ? OR expires_at < ? LIMIT ?",
        )
        .bind(&cutoff)
        .bind(&cutoff)
        .bind(SWEEP_BATCH_ROWS)
        .fetch_all(pool)
        .await?;
        if ids.is_empty() {
            return Ok(deleted);
        }
        let ids = serde_json::json!(ids).to_string();
        let mut tx = pool.begin().await?;
        for sql in [
            "DELETE FROM project_token WHERE grant_id IN (SELECT value FROM json_each(?))",
            "DELETE FROM void_operator_session WHERE grant_id IN (SELECT value FROM json_each(?))",
        ] {
            sqlx::query(sql).bind(&ids).execute(&mut *tx).await?;
        }
        let done = sqlx::query("DELETE FROM `grant` WHERE id IN (SELECT value FROM json_each(?))")
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        deleted += done.rows_affected();
    }
}

/// Delete audit rows past their keep: routine rows after a week, the rest
/// after 90 days. Refusals and failures are never routine.
async fn sweep_audit(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let keep = cutoff(chrono::Duration::days(AUDIT_KEEP_DAYS));
    let routine_keep = cutoff(chrono::Duration::days(AUDIT_ROUTINE_KEEP_DAYS));
    let mut deleted = 0u64;
    loop {
        let done = sqlx::query(
            "DELETE FROM audit_log WHERE id IN ( \
               SELECT id FROM audit_log \
               WHERE ts < ? \
                  OR (ts < ? AND outcome = 'ok' AND (action = 'usage.read' \
                      OR (action = 'grant.mint' AND NOT EXISTS ( \
                            SELECT 1 FROM json_each(audit_log.scopes) \
                            WHERE value NOT IN ('project:read', 'project:data:read'))))) \
               LIMIT ?)",
        )
        .bind(&keep)
        .bind(&routine_keep)
        .bind(SWEEP_BATCH_ROWS)
        .execute(pool)
        .await?
        .rows_affected();
        deleted += done;
        if done < SWEEP_BATCH_ROWS as u64 {
            return Ok(deleted);
        }
    }
}

/// Delete old request counts. Each project keeps its newest minute, which
/// says when it was last visited.
async fn sweep_request_minutes(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let cutoff = cutoff(chrono::Duration::days(REQUEST_MINUTES_KEEP_DAYS));
    let mut deleted = 0u64;
    loop {
        let done = sqlx::query(
            "DELETE FROM edge_minute WHERE rowid IN ( \
               SELECT m.rowid FROM edge_minute m WHERE m.minute_ts < ? \
                 AND EXISTS (SELECT 1 FROM edge_minute n \
                             WHERE n.app_id = m.app_id AND n.minute_ts > m.minute_ts) \
               LIMIT ?)",
        )
        .bind(&cutoff)
        .bind(SWEEP_BATCH_ROWS)
        .execute(pool)
        .await?
        .rows_affected();
        deleted += done;
        if done < SWEEP_BATCH_ROWS as u64 {
            return Ok(deleted);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::{self, Resource, Scope};
    use crate::db::connect;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-retention");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    async fn seed_principal(pool: &SqlitePool) {
        sqlx::query("INSERT INTO principal (id, kind, display, created_at) VALUES ('op-1', 'operator', 'o', '2026-01-01T00:00:00.000Z')")
            .execute(pool)
            .await
            .expect("seed principal");
    }

    fn days_ago(days: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::days(days))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    }

    async fn seed_grant(
        pool: &SqlitePool,
        label: &str,
        expires_at: Option<&str>,
        revoked_at: Option<&str>,
    ) -> (String, String) {
        let (meta, bearer) = authority::grants::create_grant(
            pool,
            &authority::grants::NewGrant {
                principal_id: "op-1".to_string(),
                label: label.to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Project {
                    project_id: "proj-1".to_string(),
                },
                expires_at: expires_at.map(str::to_string),
            },
        )
        .await
        .expect("mint grant");
        if let Some(revoked) = revoked_at {
            sqlx::query("UPDATE `grant` SET revoked_at = ? WHERE id = ?")
                .bind(revoked)
                .bind(&meta.id)
                .execute(pool)
                .await
                .expect("revoke at");
        }
        (meta.id, bearer)
    }

    async fn grant_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM `grant`")
            .fetch_one(pool)
            .await
            .expect("count grants")
    }

    async fn audit_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
            .fetch_one(pool)
            .await
            .expect("count audit")
    }

    async fn seed_audit(
        pool: &SqlitePool,
        ts: &str,
        action: &str,
        scopes: &str,
        outcome: &str,
        grant_id: &str,
    ) {
        sqlx::query(
            "INSERT INTO audit_log (ts, actor_id, grant_id, action, scopes, outcome) \
             VALUES (?, 'op-1', ?, ?, ?, ?)",
        )
        .bind(ts)
        .bind(grant_id)
        .bind(action)
        .bind(scopes)
        .bind(outcome)
        .execute(pool)
        .await
        .expect("seed audit");
    }

    /// The sweep keeps live and recently dead grants, and removes the rest.
    #[tokio::test]
    async fn sweep_keeps_live_and_recent_grants() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool).await;
        let live = days_ago(-30);
        let (kept_live, _) = seed_grant(&pool, "live", Some(&live), None).await;
        let (kept_exp, _) = seed_grant(&pool, "recent-exp", Some(&days_ago(0)), None).await;
        let (kept_rev, _) = seed_grant(&pool, "recent-rev", Some(&live), Some(&days_ago(0))).await;
        seed_grant(&pool, "old-exp", Some(&days_ago(2)), None).await;
        seed_grant(&pool, "old-rev", Some(&live), Some(&days_ago(2))).await;
        assert_eq!(sweep_grants(&pool).await.expect("sweep"), 2);
        assert_eq!(grant_count(&pool).await, 3);
        for id in [kept_live, kept_exp, kept_rev] {
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM `grant` WHERE id = ?")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .expect("count one");
            assert_eq!(n, 1, "{id} survives");
        }
    }

    /// Marker and session rows naming a swept grant go with it; markers of
    /// kept grants stay.
    #[tokio::test]
    async fn sweep_removes_rows_naming_dead_grants() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool).await;
        let live = days_ago(-30);
        let (dead, _) = seed_grant(&pool, "dead", Some(&days_ago(2)), None).await;
        let (kept, _) = seed_grant(&pool, "kept", Some(&live), None).await;
        let mut conn = pool.acquire().await.expect("conn");
        authority::grants::mark_project_token(&mut conn, &dead)
            .await
            .expect("mark dead");
        authority::grants::mark_project_token(&mut conn, &kept)
            .await
            .expect("mark kept");
        sqlx::query(
            "INSERT INTO void_operator_session (id, principal_id, grant_id, expires_at, created_at)              VALUES ('s-dead', 'op-1', ?, ?, ?)",
        )
        .bind(&dead)
        .bind(days_ago(2))
        .bind(days_ago(3))
        .execute(&pool)
        .await
        .expect("seed session");
        assert_eq!(sweep_grants(&pool).await.expect("sweep"), 1);
        assert!(!authority::grants::is_project_token(&pool, &dead)
            .await
            .expect("token check"));
        assert!(authority::grants::is_project_token(&pool, &kept)
            .await
            .expect("token check"));
        let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM void_operator_session")
            .fetch_one(&pool)
            .await
            .expect("count sessions");
        assert_eq!(sessions, 0);
    }

    /// A deleted grant refuses exactly like an expired one: `authenticate`
    /// reads both as `None` (never an error, never a pass).
    #[tokio::test]
    async fn missing_grant_refuses_like_expired() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool).await;
        let (doomed, bearer) = seed_grant(&pool, "doomed", Some(&days_ago(-30)), None).await;
        let (_, expired_bearer) = seed_grant(&pool, "expired", Some(&days_ago(2)), None).await;
        assert!(authority::authenticate(&pool, &bearer)
            .await
            .expect("db")
            .is_some());
        sqlx::query("DELETE FROM `grant` WHERE id = ?")
            .bind(&doomed)
            .execute(&pool)
            .await
            .expect("delete grant");
        assert!(authority::authenticate(&pool, &bearer)
            .await
            .expect("db")
            .is_none());
        assert!(authority::authenticate(&pool, &expired_bearer)
            .await
            .expect("db")
            .is_none());
        assert!(authority::authenticate(&pool, "no-such-bearer")
            .await
            .expect("db")
            .is_none());
    }

    /// Audit keep: 89-day history and every denial stay; routine machine
    /// rows go after a week, everything else after 90 days.
    #[tokio::test]
    async fn sweep_keeps_history_and_denials() {
        let (pool, _guard) = pool().await;
        seed_principal(&pool).await;
        // Kept: recent routine rows, 89-day-old history of every kind,
        // and denials at any age inside the window.
        seed_audit(&pool, &days_ago(1), "usage.read", "[]", "ok", "g-1").await;
        seed_audit(&pool, &days_ago(89), "project.labels", "[]", "ok", "g-1").await;
        seed_audit(&pool, &days_ago(8), "usage.read", "[]", "denied", "g-1").await;
        seed_audit(
            &pool,
            &days_ago(8),
            "grant.mint",
            r#"["project:read"]"#,
            "denied",
            "g-1",
        )
        .await;
        seed_audit(
            &pool,
            &days_ago(8),
            "grant.mint",
            r#"["project:deploy"]"#,
            "ok",
            "g-1",
        )
        .await;
        seed_audit(
            &pool,
            &days_ago(89),
            "grant.mint",
            r#"["project:deploy"]"#,
            "ok",
            "g-1",
        )
        .await;
        // Removed: routine rows past a week, everything past 90 days.
        seed_audit(&pool, &days_ago(8), "usage.read", "[]", "ok", "g-1").await;
        seed_audit(
            &pool,
            &days_ago(8),
            "grant.mint",
            r#"["project:read"]"#,
            "ok",
            "g-1",
        )
        .await;
        seed_audit(
            &pool,
            &days_ago(8),
            "grant.mint",
            r#"["project:data:read"]"#,
            "ok",
            "g-1",
        )
        .await;
        seed_audit(&pool, &days_ago(91), "usage.read", "[]", "ok", "g-1").await;
        seed_audit(&pool, &days_ago(91), "usage.read", "[]", "denied", "g-1").await;
        seed_audit(&pool, &days_ago(91), "project.labels", "[]", "ok", "g-1").await;
        // Deleted: the three 8-day-old routine rows (past the 7-day
        // routine keep) and all three 91-day-old rows (past the 90-day
        // keep). Kept: the recent routine row, the 89-day-old project
        // row, the two 8-day-old denials, and both deploy-scope mints
        // inside the 90-day window.
        assert_eq!(sweep_audit(&pool).await.expect("sweep"), 6);
        assert_eq!(audit_count(&pool).await, 6);
    }

    /// Old minutes go, but a project nobody visited since keeps its last one.
    #[tokio::test]
    async fn sweep_keeps_the_last_visit() {
        let (pool, _guard) = pool().await;
        let minute = |days: i64| format!("{}Z", &days_ago(days)[..16]);
        let mut apps = Vec::new();
        for (slug, latest) in [("quiet", minute(100)), ("busy", minute(1))] {
            let app = crate::db::create_app(
                &pool,
                &crate::config::config_for_tests(),
                crate::db::NewApp {
                    name: slug,
                    slug,
                    user_id: "local",
                    subdomain: &format!("{slug}.localhost"),
                    listen: 30000,
                    internal: 30001,
                },
            )
            .await
            .expect("seed app");
            crate::db::record_edge_minutes(
                &pool,
                &app.id,
                &[(minute(200), 1), (latest.clone(), 1)],
            )
            .await
            .expect("seed minutes");
            apps.push((app.id, latest));
        }
        assert_eq!(sweep_request_minutes(&pool).await.expect("sweep"), 2);
        for (app, latest) in apps {
            assert_eq!(
                crate::db::last_edge_minute(&pool, &app)
                    .await
                    .expect("last"),
                Some(latest)
            );
        }
    }
}
