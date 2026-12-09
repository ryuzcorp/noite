//! Ordered forward schema steps (`schema_version::Plan::Migrate`).
//!
//! `schema.sql` is still the complete shape of a fresh database, applied on
//! every boot. When the stored stamp is older than this build, `run` executes
//! each step from the stored stamp up to the build stamp *before* that
//! schema apply, then the apply adds whatever tables the steps did not and
//! stamps the new version. The next schema change appends one match arm to
//! [`run`] and one `step_*` function — nothing else learns a new shape.
//!
//! Step contract (mechanical, reviewed per step):
//! - Steps run on a pooled connection with **no open transaction** and
//!   `PRAGMA foreign_keys` managed by the step itself: the 12-step table
//!   rebuild below needs the pragma `OFF` outside a transaction (inside one
//!   it is a silent no-op, and dropping the parent with the pragma `ON`
//!   cascades into the child rows).
//! - Every step is re-runnable: a crash between the step's commit and the
//!   final stamp re-runs the step on the next boot, so each step's
//!   statements must also be valid on an already-stepped database.
//! - `run` snapshots the database (`VACUUM INTO` beside the live file)
//!   before the first step. A failed step refuses the boot with the
//!   pre-step copy still on disk.

use anyhow::{bail, Context};
use sqlx::SqliteConnection;

/// Run every step from `from` (exclusive) up to `latest` (inclusive).
/// Requires a connection with no open transaction; leaves `PRAGMA
/// foreign_keys` as it found it.
pub async fn run(conn: &mut SqliteConnection, from: i64, latest: i64) -> anyhow::Result<()> {
    snapshot_before_migrate(conn, from).await?;
    let mut version = from;
    while version < latest {
        match version {
            300 => {
                step_300_to_301(conn).await?;
                version = 301;
            }
            other => bail!("no migration step from schema version {other}"),
        }
    }
    Ok(())
}

/// Consistent pre-migration copy beside the live file
/// (`<live>.pre-<from>.sqlite`), so a refused or interrupted upgrade keeps
/// the old database on disk next to the live one. In-memory databases
/// (tests) have no file to copy and skip the snapshot.
async fn snapshot_before_migrate(conn: &mut SqliteConnection, from: i64) -> anyhow::Result<()> {
    let main: Option<String> =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .fetch_optional(&mut *conn)
            .await
            .context("locate the live database file")?;
    let Some(file) = main.filter(|file| !file.is_empty() && file != ":memory:") else {
        return Ok(());
    };
    let target = format!("{file}.pre-{from}.sqlite");
    // `VACUUM INTO` refuses an existing file; a previous attempt's copy is
    // stale by definition (it predates this run), so it goes first. Any
    // other removal failure refuses the migration before anything mutates.
    match tokio::fs::remove_file(&target).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => bail!("remove stale pre-migration snapshot {target}: {e:#}"),
    }
    let sql = format!("VACUUM INTO '{}'", target.replace('\'', "''"));
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(&mut *conn)
        .await
        .with_context(|| format!("snapshot the database to {target}"))?;
    tracing::info!(target, from, "pre-migration database snapshot written");
    Ok(())
}

/// 300 → 301: widen `principal.kind` to `('operator', 'ci', 'agent',
/// 'service')` (stack spec §4.3). SQLite has no `ALTER CHECK`, so the table
/// is rebuilt with the 12-step procedure: pragma off, explicit transaction,
/// new table, copy, drop, rename, indexes/triggers replayed, integrity
/// check, commit, pragma back on.
///
/// Re-runnable: every statement is also valid on an already-rebuilt table
/// (the crashed run's commit stands, the stamp never landed), so a boot
/// after a crash between this commit and the 301 stamp simply rebuilds
/// again and proceeds.
pub(crate) async fn step_300_to_301(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    // The pool sets `foreign_keys = ON` per connection; the rebuild needs it
    // `OFF` outside a transaction (a no-op inside one). Restored below on
    // both paths, so a failed step never leaks the pragma into the pool.
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .context("disable foreign keys for the principal rebuild")?;
    let out = rebuild_principal_300_to_301(&mut *conn).await;
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .context("restore foreign keys after the principal rebuild")?;
    out
}

async fn rebuild_principal_300_to_301(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    let principals_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principal")
        .fetch_one(&mut *conn)
        .await
        .context("count principals before the rebuild")?;
    let grants_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM main.grant")
        .fetch_one(&mut *conn)
        .await
        .context("count grants before the rebuild")?;
    // Indexes/triggers on `principal` (none in the 300 schema) must survive
    // the rebuild: capture their DDL now, replay it after the rename.
    let extras: Vec<String> = sqlx::query_scalar(
        "SELECT sql FROM main.sqlite_master WHERE tbl_name = 'principal' \
         AND type IN ('index', 'trigger') AND sql IS NOT NULL",
    )
    .fetch_all(&mut *conn)
    .await
    .context("capture principal indexes and triggers")?;
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *conn)
        .await
        .context("begin the principal rebuild")?;
    let rebuilt = async {
        sqlx::query("DROP TABLE IF EXISTS principal_new")
            .execute(&mut *conn)
            .await
            .context("drop a crashed run's principal_new")?;
        sqlx::query(
            "CREATE TABLE principal_new ( \
               id TEXT PRIMARY KEY NOT NULL, \
               kind TEXT NOT NULL DEFAULT 'operator' \
                 CHECK (kind IN ('operator', 'ci', 'agent', 'service')), \
               display TEXT NOT NULL DEFAULT '', \
               created_at TEXT NOT NULL, \
               disabled_at TEXT \
             )",
        )
        .execute(&mut *conn)
        .await
        .context("create principal_new")?;
        sqlx::query(
            "INSERT INTO principal_new (id, kind, display, created_at, disabled_at) \
             SELECT id, kind, display, created_at, disabled_at FROM principal",
        )
        .execute(&mut *conn)
        .await
        .context("copy principals")?;
        sqlx::query("DROP TABLE principal")
            .execute(&mut *conn)
            .await
            .context("drop the old principal table")?;
        sqlx::query("ALTER TABLE principal_new RENAME TO principal")
            .execute(&mut *conn)
            .await
            .context("rename principal_new into place")?;
        for ddl in &extras {
            sqlx::query(sqlx::AssertSqlSafe(ddl.clone()))
                .execute(&mut *conn)
                .await
                .with_context(|| format!("replay principal DDL: {ddl}"))?;
        }
        // The foreign keys were off for the surgery: prove the references
        // still resolve before the commit makes it durable.
        let violations: Vec<(String, i64, String, i64)> =
            sqlx::query_as("PRAGMA foreign_key_check")
                .fetch_all(&mut *conn)
                .await
                .context("check foreign keys after the rebuild")?;
        if !violations.is_empty() {
            bail!("foreign key violations after the principal rebuild: {violations:?}");
        }
        let principals_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principal")
            .fetch_one(&mut *conn)
            .await
            .context("count principals after the rebuild")?;
        let grants_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM main.grant")
            .fetch_one(&mut *conn)
            .await
            .context("count grants after the rebuild")?;
        if principals_after != principals_before || grants_after != grants_before {
            bail!(
                "principal rebuild lost rows: principals {principals_before} -> {principals_after}, \
                 grants {grants_before} -> {grants_after}"
            );
        }
        anyhow::Result::<()>::Ok(())
    }
    .await;
    match rebuilt {
        Ok(()) => {
            sqlx::query("COMMIT")
                .execute(&mut *conn)
                .await
                .context("commit the principal rebuild")?;
            tracing::info!("migrated principal to schema 301 (service kind)");
            Ok(())
        }
        Err(e) => {
            sqlx::query("ROLLBACK")
                .execute(&mut *conn)
                .await
                .context("roll back the failed principal rebuild")?;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Connection;

    /// A 300-stamped database as the 0.3.x releases left it: the exact
    /// `principal` / `grant` / `entitlement` / `audit_log` DDL from the 300
    /// schema (`git show origin/main:apps/runner/schema.sql`), with rows in
    /// every identity table. The test applies the *current* schema on top,
    /// so the migration step under test is always the real one.
    const SCHEMA_300_IDENTITY: &str = "
        CREATE TABLE principal (
          id TEXT PRIMARY KEY NOT NULL,
          kind TEXT NOT NULL DEFAULT 'operator' CHECK (kind IN ('operator', 'ci', 'agent')),
          display TEXT NOT NULL DEFAULT '',
          created_at TEXT NOT NULL,
          disabled_at TEXT
        );
        CREATE TABLE `grant` (
          id TEXT PRIMARY KEY NOT NULL,
          principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
          label TEXT NOT NULL DEFAULT '',
          token_digest TEXT NOT NULL UNIQUE,
          scopes TEXT NOT NULL,
          resource_type TEXT NOT NULL CHECK (resource_type IN ('instance', 'project', 'target')),
          project_id TEXT,
          target_id TEXT,
          expires_at TEXT,
          revoked_at TEXT,
          created_at TEXT NOT NULL
        );
        CREATE TABLE entitlement (
          id TEXT PRIMARY KEY NOT NULL,
          principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
          label TEXT NOT NULL DEFAULT '',
          scopes TEXT NOT NULL,
          resource_type TEXT NOT NULL CHECK (resource_type IN ('instance', 'project', 'target')),
          project_id TEXT,
          target_id TEXT,
          created_at TEXT NOT NULL,
          revoked_at TEXT
        );
        CREATE TABLE audit_log (
          id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
          ts TEXT NOT NULL,
          actor_id TEXT NOT NULL DEFAULT '',
          grant_id TEXT NOT NULL DEFAULT '',
          action TEXT NOT NULL,
          project_id TEXT,
          target_id TEXT,
          sha TEXT,
          scopes TEXT NOT NULL DEFAULT '[]',
          outcome TEXT NOT NULL
        );";

    async fn memory_300() -> SqliteConnection {
        let mut conn = SqliteConnection::connect("sqlite::memory:")
            .await
            .expect("memory db");
        sqlx::raw_sql(SCHEMA_300_IDENTITY)
            .execute(&mut conn)
            .await
            .expect("300 identity schema");
        sqlx::raw_sql(
            "INSERT INTO principal (id, kind, display, created_at) \
             VALUES ('op-1', 'operator', 'ada', '2026-01-01T00:00:00.000Z'), \
                    ('ci-1', 'ci', 'deploy key', '2026-01-02T00:00:00.000Z'); \
             INSERT INTO `grant` (id, principal_id, label, token_digest, scopes, resource_type, project_id, created_at) \
             VALUES ('g-1', 'op-1', 'admin', 'aa', '[\"instance:admin\"]', 'instance', NULL, '2026-01-01T00:00:00.000Z'), \
                    ('g-2', 'ci-1', 'key', 'bb', '[\"project:deploy\"]', 'project', 'proj-1', '2026-01-02T00:00:00.000Z'); \
             INSERT INTO entitlement (id, principal_id, label, scopes, resource_type, created_at) \
             VALUES ('e-1', 'op-1', 'standing', '[\"instance:admin\"]', 'instance', '2026-01-01T00:00:00.000Z'); \
             INSERT INTO audit_log (ts, actor_id, grant_id, action, scopes, outcome) \
             VALUES ('2026-01-01T00:00:00.000Z', 'op-1', 'g-1', 'grant.create', '[\"instance:admin\"]', 'ok'); \
             PRAGMA main.user_version = 300;",
        )
        .execute(&mut conn)
        .await
        .expect("seed 300 rows");
        conn
    }

    async fn counts(conn: &mut SqliteConnection) -> (i64, i64, i64, i64, i64) {
        let p: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principal")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let g: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM main.grant")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let e: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM entitlement")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let a: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let v: i64 = sqlx::query_scalar("PRAGMA main.user_version")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        (p, g, e, a, v)
    }

    #[tokio::test]
    async fn migrate_300_to_301_keeps_rows_and_fks() {
        let mut conn = memory_300().await;
        crate::schema_version::apply(
            &mut conn,
            include_str!("../schema.sql"),
            crate::schema_version::SCHEMA_VERSION,
        )
        .await
        .expect("migrate");
        // All identity rows survive, with the new stamp.
        assert_eq!(counts(&mut conn).await, (2, 2, 1, 1, 301));
        // The grant still joins its principal: the FK survived the rebuild.
        let joined: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM main.grant g JOIN principal p ON p.id = g.principal_id",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(joined, 2);
        // ... and the widened vocabulary is live: a service principal inserts.
        sqlx::query(
            "INSERT INTO principal (id, kind, display, created_at) \
             VALUES ('svc-1', 'service', 'outer', '2026-01-03T00:00:00.000Z')",
        )
        .execute(&mut conn)
        .await
        .expect("service kind inserts after migrate");
        // The new tables arrived with the schema apply.
        for table in ["project_label", "project_create_idempotency"] {
            let found: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = ?",
            )
            .bind(table)
            .fetch_one(&mut conn)
            .await
            .unwrap();
            assert_eq!(found, 1, "{table} exists after migrate");
        }
    }

    #[tokio::test]
    async fn crash_between_rebuild_and_stamp_reruns_cleanly() {
        // A crash after the rebuild commit but before the stamp: simulate by
        // running only the step, then the full apply on top.
        let mut conn = memory_300().await;
        step_300_to_301(&mut conn).await.expect("rebuild only");
        // The stamp never landed, so the next boot sees 300 again.
        assert_eq!(counts(&mut conn).await, (2, 2, 1, 1, 300));
        crate::schema_version::apply(
            &mut conn,
            include_str!("../schema.sql"),
            crate::schema_version::SCHEMA_VERSION,
        )
        .await
        .expect("re-run after the crash");
        assert_eq!(counts(&mut conn).await, (2, 2, 1, 1, 301));
    }

    #[tokio::test]
    async fn migrate_rejects_a_newer_version_with_no_step() {
        let mut conn = memory_300().await;
        let err = run(&mut conn, 301, 302)
            .await
            .expect_err("no 301->302 step");
        assert!(err.to_string().contains("no migration step"), "{err:#}");
        assert_eq!(counts(&mut conn).await.4, 300);
    }

    #[tokio::test]
    async fn migrate_leaves_fk_enforcement_on() {
        let mut conn = memory_300().await;
        run(&mut conn, 300, 301).await.expect("migrate");
        let fks: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(fks, 1, "foreign_keys restored after the step");
        // ... and enforced: a grant for a missing principal refuses.
        let bad = sqlx::query(
            "INSERT INTO `grant` (id, principal_id, token_digest, scopes, resource_type, created_at) \
             VALUES ('g-x', 'missing', 'cc', '[]', 'instance', '2026-01-03T00:00:00.000Z')",
        )
        .execute(&mut conn)
        .await;
        assert!(bad.is_err(), "FK enforcement is back on");
    }
}
