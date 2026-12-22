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
            301 => {
                step_301_to_302(conn).await?;
                version = 302;
            }
            302 => {
                step_302_to_303(conn).await?;
                version = 303;
            }
            303 => {
                step_303_to_304_activated_config_fingerprint(conn).await?;
                version = 304;
            }
            304 => {
                step_304_to_305(conn).await?;
                version = 305;
            }
            305 => {
                step_305_to_306(conn).await?;
                version = 306;
            }
            306 => {
                step_306_to_307(conn).await?;
                version = 307;
            }
            307 => {
                step_307_to_308(conn).await?;
                version = 308;
            }
            308 => {
                step_308_to_309(conn).await?;
                version = 309;
            }
            309 => {
                step_309_to_310(conn).await?;
                version = 310;
            }
            310 => {
                step_310_to_311(conn).await?;
                version = 311;
            }
            311 => {
                step_311_to_312(conn).await?;
                version = 312;
            }
            312 => {
                step_312_to_313(conn).await?;
                version = 313;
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

/// 301 → 302: add the per-project fleet CPU and pids caps to `app_limit`
/// (stack spec §4.4: `cpu.max`, `memory.max`, `pids.max` set through
/// `PUT …/limits`). Two additive `ALTER TABLE ADD COLUMN` statements; SQLite
/// refuses a duplicate column, so each is guarded by `pragma_table_info` and
/// a crash between the ALTER and the stamp re-runs cleanly.
///
/// A database without `app_limit` (only the narrow identity fixtures) skips
/// the step: the schema apply that follows creates the full table shape.
pub(crate) async fn step_301_to_302(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    let present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'app_limit'",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe app_limit before the additive step")?;
    if present == 0 {
        return Ok(());
    }
    for (column, ddl) in [
        (
            "cpu_max_percent",
            "ALTER TABLE app_limit ADD COLUMN cpu_max_percent INTEGER",
        ),
        (
            "pids_max",
            "ALTER TABLE app_limit ADD COLUMN pids_max INTEGER",
        ),
    ] {
        let exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('app_limit') WHERE name = ?",
        )
        .bind(column)
        .fetch_one(&mut *conn)
        .await
        .with_context(|| format!("probe app_limit.{column}"))?;
        if exists == 0 {
            sqlx::query(ddl)
                .execute(&mut *conn)
                .await
                .with_context(|| format!("add app_limit.{column}"))?;
        }
    }
    tracing::info!("migrated app_limit to schema 302 (per-project cpu/pids caps)");
    Ok(())
}

/// 302 → 303: add the nullable `build_stage_ms` builder-stage measurement to
/// `deploy` and `project_build` (the persisted monotonic install/build time
/// per attempt; NULL means unknown). Additive `ALTER TABLE ADD COLUMN`;
/// SQLite refuses a duplicate column, so each is guarded by
/// `pragma_table_info` and a crash between the ALTER and the stamp re-runs
/// cleanly.
///
/// A database without either table (only the narrow identity fixtures) skips
/// it: the schema apply that follows creates the full table shape.
pub(crate) async fn step_302_to_303(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    for table in ["deploy", "project_build"] {
        let present: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(&mut *conn)
        .await
        .with_context(|| format!("probe {table} before the additive step"))?;
        if present == 0 {
            continue;
        }
        let exists: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?"
        )))
        .bind("build_stage_ms")
        .fetch_one(&mut *conn)
        .await
        .with_context(|| format!("probe {table}.build_stage_ms"))?;
        if exists == 0 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE {table} ADD COLUMN build_stage_ms INTEGER"
            )))
            .execute(&mut *conn)
            .await
            .with_context(|| format!("add {table}.build_stage_ms"))?;
        }
    }
    tracing::info!("migrated deploy/project_build to schema 303 (build_stage_ms)");
    Ok(())
}

/// 303 → 304: add the exact activated-config fingerprint to
/// `target_deployment`. The table is created by `schema.targets.sql`, which
/// boot applies after this migration, so a table that does not exist yet is
/// a no-op: the fresh CREATE already carries the column. Re-runnable because
/// a crash between the ALTER commit and the stamp re-enters here.
pub(crate) async fn step_303_to_304_activated_config_fingerprint(
    conn: &mut SqliteConnection,
) -> anyhow::Result<()> {
    let table: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'target_deployment'",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe target_deployment for schema 304")?;
    if table == 0 {
        tracing::info!("schema 304: target_deployment absent; fresh schema carries the column");
        return Ok(());
    }
    let column: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('target_deployment') \
         WHERE name = 'activated_config_fingerprint'",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe target_deployment.activated_config_fingerprint")?;
    if column == 0 {
        sqlx::query("ALTER TABLE target_deployment ADD COLUMN activated_config_fingerprint TEXT")
            .execute(&mut *conn)
            .await
            .context("add target_deployment.activated_config_fingerprint")?;
    }
    tracing::info!("migrated target_deployment to schema 304 (activated_config_fingerprint)");
    Ok(())
}

/// 304 → 305: add the transfer destination write-embargo row. The table is
/// empty until a create opts into a destination, so existing projects keep
/// their writer behavior. `schema.sql` carries the same shape.
pub(crate) async fn step_304_to_305(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    sqlx::query(
        r#"CREATE TABLE IF NOT EXISTS project_write_embargo (
            app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('transfer_destination')),
            generation TEXT NOT NULL,
            operation_key TEXT NOT NULL,
            phase TEXT NOT NULL CHECK (phase IN (
                'quarantine','staging','staged','preparing','released','aborting','aborted')),
            owner_principal_id TEXT NOT NULL DEFAULT '',
            claim_token TEXT,
            staged_sha TEXT,
            staged_receipt_sha256 TEXT,
            abort_token TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            staged_at TEXT,
            prepared_at TEXT,
            released_at TEXT,
            aborted_at TEXT
        )"#,
    )
    .execute(&mut *conn)
    .await
    .context("create project_write_embargo")?;
    tracing::info!("migrated to schema 305 (project_write_embargo)");

    Ok(())
}

/// 305 → 306: add the `void_upload.store` flag so 1.15 module-store upload
/// rows write to the project-scoped CAS and legacy rows keep the global key.
/// `void_upload` exists since 0.3; a narrow fixture without it skips here
/// (the schema apply creates the fresh shape). Guarded by `pragma_table_info`
/// so a crash between the ALTER and the stamp re-runs cleanly.
pub(crate) async fn step_305_to_306(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    let present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'void_upload'",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe void_upload before the additive step")?;
    if present == 0 {
        return Ok(());
    }
    let exists: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info('void_upload') WHERE name = ?")
            .bind("store")
            .fetch_one(&mut *conn)
            .await
            .context("probe void_upload.store")?;
    if exists == 0 {
        sqlx::query("ALTER TABLE void_upload ADD COLUMN store INTEGER NOT NULL DEFAULT 0")
            .execute(&mut *conn)
            .await
            .context("add void_upload.store")?;
    }
    tracing::info!("migrated void_upload to schema 306 (store flag)");
    Ok(())
}

/// 306 → 307: add `project_build.log_seq_base` (lines dropped from the bounded
/// tail; offsets Void build-log seq cursors). Additive `ALTER TABLE ADD
/// COLUMN` guarded by `pragma_table_info` so a crash before the stamp re-runs
/// cleanly; a database without the table skips it (fresh schema carries it).
pub(crate) async fn step_306_to_307(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    let table: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'project_build'",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe project_build for schema 307")?;
    if table == 0 {
        tracing::info!("schema 307: project_build absent; fresh schema carries the column");
        return Ok(());
    }
    let column: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('project_build') \
         WHERE name = 'log_seq_base'",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe project_build.log_seq_base")?;
    if column == 0 {
        sqlx::query("ALTER TABLE project_build ADD COLUMN log_seq_base INTEGER NOT NULL DEFAULT 0")
            .execute(&mut *conn)
            .await
            .context("add project_build.log_seq_base")?;
    }
    tracing::info!("migrated project_build to schema 307 (log_seq_base)");
    Ok(())
}

/// 307 → 308: add the Void CAS GC tables (deployment blob references,
/// finalize pins, per-project inventory/GC counters and the sweep cursor).
/// Idempotent `CREATE ... IF NOT EXISTS` so a crash before the stamp re-runs
/// cleanly; fresh installs get the same shape from `schema.sql`.
pub(crate) async fn step_307_to_308(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS void_deployment_blob (
           deployment_id TEXT NOT NULL,
           project_id TEXT NOT NULL,
           object_key TEXT NOT NULL,
           created_at TEXT NOT NULL,
           PRIMARY KEY (deployment_id, object_key)
         );
         CREATE INDEX IF NOT EXISTS idx_void_deployment_blob_key
           ON void_deployment_blob(object_key);
         CREATE TABLE IF NOT EXISTS void_cas_pin (
           object_key TEXT NOT NULL,
           owner TEXT NOT NULL,
           expires_at TEXT NOT NULL,
           PRIMARY KEY (object_key, owner)
         );
         CREATE INDEX IF NOT EXISTS idx_void_cas_pin_expires
           ON void_cas_pin(expires_at);
         CREATE TABLE IF NOT EXISTS void_cas_usage (
           project_id TEXT PRIMARY KEY NOT NULL,
           blobs INTEGER NOT NULL DEFAULT 0,
           bytes INTEGER NOT NULL DEFAULT 0,
           staged_blobs INTEGER NOT NULL DEFAULT 0,
           staged_bytes INTEGER NOT NULL DEFAULT 0,
           deleted_blobs INTEGER NOT NULL DEFAULT 0,
           deleted_bytes INTEGER NOT NULL DEFAULT 0,
           updated_at TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS void_cas_gc_hour (
           project_id TEXT NOT NULL,
           bucket_hour TEXT NOT NULL,
           blobs INTEGER NOT NULL DEFAULT 0,
           bytes INTEGER NOT NULL DEFAULT 0,
           PRIMARY KEY (project_id, bucket_hour)
         );
         CREATE TABLE IF NOT EXISTS void_cas_gc_state (
           id INTEGER PRIMARY KEY CHECK (id = 1),
           continuation TEXT,
           updated_at TEXT NOT NULL
         );",
    )
    .execute(&mut *conn)
    .await
    .context("create Void CAS GC tables")?;
    heal_void_cas_gc_schema(&mut *conn)
        .await
        .context("heal Void CAS GC tables")?;
    tracing::info!("migrated to schema 308 (Void CAS GC tables)");
    Ok(())
}

/// 308 → 309: add `grant.origin` for human-account revocation, and change
/// `identity_session.auth_method`'s default to `email_code`. Both changes
/// are guarded so a crash before the stamp re-runs cleanly and databases
/// without the tables (or already carrying the new shape) skip cleanly.
pub(crate) async fn step_308_to_309(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    let grant_present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'grant'",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe grant for schema 309")?;
    if grant_present > 0 {
        let origin_exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('grant') WHERE name = 'origin'",
        )
        .fetch_one(&mut *conn)
        .await
        .context("probe grant.origin")?;
        if origin_exists == 0 {
            sqlx::query("ALTER TABLE grant ADD COLUMN origin TEXT NOT NULL DEFAULT 'manual'")
                .execute(&mut *conn)
                .await
                .context("add grant.origin")?;
        }
    }

    let session_present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'identity_session'",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe identity_session for schema 309")?;
    if session_present > 0 {
        // SQLite cannot ALTER a column default; rebuild only when the
        // existing auth_method column is missing or still defaults to
        // `passkey`.
        let auth_default: Option<Option<String>> = sqlx::query_scalar(
            "SELECT dflt_value FROM pragma_table_info('identity_session') \
             WHERE name = 'auth_method'",
        )
        .fetch_optional(&mut *conn)
        .await
        .context("probe identity_session.auth_method")?;
        let default_ok = auth_default
            .as_ref()
            .and_then(|value| value.as_deref())
            .is_some_and(|value| value.trim_matches('\'') == "email_code");
        if !default_ok {
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *conn)
                .await
                .context("disable foreign keys for the identity_session rebuild")?;
            let out = rebuild_identity_session_308_to_309(&mut *conn).await;
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut *conn)
                .await
                .context("restore foreign keys after the identity_session rebuild")?;
            out?;
        }
    }
    tracing::info!("migrated to schema 309 (grant.origin, identity_session auth_method default)");
    Ok(())
}

/// 309 → 310: carry passkey assertion times (`auth_time`) through operator
/// hand-off codes, runner sessions, OAuth codes/refresh families and Noite ID
/// refresh tokens, and bind operator codes to their hand-off state digest.
/// Every column addition is guarded so a crash before the stamp re-runs
/// cleanly and already-migrated or table-less databases are no-ops.
pub(crate) async fn step_309_to_310(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    for (table, column, definition) in [
        (
            "identity_operator_code",
            "state_digest",
            "TEXT NOT NULL DEFAULT ''",
        ),
        (
            "identity_operator_code",
            "auth_time",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        ("auth_session", "auth_time", "INTEGER NOT NULL DEFAULT 0"),
        ("oauth_code", "auth_time", "INTEGER NOT NULL DEFAULT 0"),
        (
            "oauth_refresh_family",
            "auth_time",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "identity_refresh_token",
            "auth_time",
            "INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        add_column_if_missing_309_to_310(conn, table, column, definition).await?;
    }
    tracing::info!("migrated to schema 310 (auth_time freshness columns, operator state_digest)");
    Ok(())
}

/// 311 → 312: workload trust — the `workload` principal kind plus one
/// operator-configured policy per project (`workload_policies`, default
/// absent which refuses) and the single-use token ids (`workload_jti`)
/// that keep a minted grant from replaying.
///
/// The kind widening rebuilds `principal` with the 12-step procedure from
/// 300 → 301 (SQLite has no `ALTER CHECK`): pragma off, explicit
/// transaction, new table, copy, drop, rename, indexes/triggers replayed,
/// integrity check, commit, pragma back on. Rerunnable: every statement is
/// also valid on an already-rebuilt table, so a boot after a crash before
/// the stamp simply rebuilds again and proceeds.
pub(crate) async fn step_311_to_312(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    // Narrow fixtures (only identity tables, no `principal`) skip the
    // rebuild: the schema apply that follows creates the full shape. The
    // workload tables below are still created (IF NOT EXISTS).
    let present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'principal'",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe principal before the rebuild")?;
    if present == 0 {
        tracing::info!("skipping principal rebuild: no principal table");
    } else {
        // The pool sets `foreign_keys = ON` per connection; the rebuild needs it
        // `OFF` outside a transaction (a no-op inside one). Restored below on
        // both paths, so a failed step never leaks the pragma into the pool.
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await
            .context("disable foreign keys for the principal rebuild")?;
        let out = rebuild_principal_311_to_312(&mut *conn).await;
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *conn)
            .await
            .context("restore foreign keys after the principal rebuild")?;
        out?;
    }
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS workload_policies (
           id TEXT PRIMARY KEY NOT NULL,
           principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
           project_id TEXT NOT NULL UNIQUE,
           scopes TEXT NOT NULL,
           created_at TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS workload_jti (
           jti TEXT PRIMARY KEY NOT NULL,
           expires_at INTEGER NOT NULL
         );",
    )
    .execute(&mut *conn)
    .await
    .context("create workload trust tables")?;
    tracing::info!("migrated to schema 312 (workload trust tables)");
    Ok(())
}

async fn rebuild_principal_311_to_312(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    let principals_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principal")
        .fetch_one(&mut *conn)
        .await
        .context("count principals before the rebuild")?;
    let grants_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM main.grant")
        .fetch_one(&mut *conn)
        .await
        .context("count grants before the rebuild")?;
    // Indexes/triggers on `principal` must survive the rebuild: capture
    // their DDL now, replay it after the rename.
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
                 CHECK (kind IN ('operator', 'ci', 'agent', 'service', 'workload')), \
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

/// 310 → 311: stamp the workload identity on `deploy` — the Cello account
/// issuer, federated issuer and worker subject a successful OIDC deploy
/// serves (see `deploy::oidc_identity`). Nullable, preserving existing
/// rows (older and non-OIDC deploys read NULL); rerunnable.
pub(crate) async fn step_310_to_311(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    for column in [
        "workload_issuer",
        "workload_federated_issuer",
        "workload_subject",
    ] {
        let present: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'deploy'",
        )
        .fetch_one(&mut *conn)
        .await
        .with_context(|| "probe deploy before the additive step")?;
        if present == 0 {
            continue;
        }
        let exists: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM pragma_table_info('deploy') WHERE name = '{column}'"
        )))
        .fetch_one(&mut *conn)
        .await
        .with_context(|| format!("probe deploy.{column}"))?;
        if exists == 0 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE deploy ADD COLUMN {column} TEXT"
            )))
            .execute(&mut *conn)
            .await
            .with_context(|| format!("add deploy.{column}"))?;
        }
    }
    tracing::info!("migrated deploy to schema 311 (workload identity columns)");
    Ok(())
}

/// 312 → 313: add the optional post-build check script to `project_build`
/// (`POST .../builds` `script`): the requested package.json script name and
/// its outcome (`pending`, `passed`, `failed`, `missing`). Both nullable, so
/// pre-313 rows and script-less checks read as no script. Additive `ALTER
/// TABLE ADD COLUMN` guarded by `pragma_table_info` so a crash before the
/// stamp re-runs cleanly; a database without the table skips it (the fresh
/// schema carries the columns).
pub(crate) async fn step_312_to_313(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    add_column_if_missing_309_to_310(conn, "project_build", "script_name", "TEXT").await?;
    add_column_if_missing_309_to_310(
        conn,
        "project_build",
        "script_status",
        "TEXT CHECK (script_status IN ('pending', 'passed', 'failed', 'missing'))",
    )
    .await?;
    tracing::info!("migrated project_build to schema 313 (check script columns)");
    Ok(())
}

async fn add_column_if_missing_309_to_310(
    conn: &mut SqliteConnection,
    table: &str,
    column: &str,
    definition: &str,
) -> anyhow::Result<()> {
    let table_present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = ?",
    )
    .bind(table)
    .fetch_one(&mut *conn)
    .await
    .with_context(|| format!("probe {table} for schema 310"))?;
    if table_present == 0 {
        return Ok(());
    }
    let info_sql = format!(
        "SELECT COUNT(*) FROM pragma_table_info('{}') WHERE name = ?",
        table.replace('\'', "''")
    );
    let column_present: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(info_sql))
        .bind(column)
        .fetch_one(&mut *conn)
        .await
        .with_context(|| format!("probe {table}.{column} for schema 310"))?;
    if column_present == 0 {
        let alter_sql = format!(
            "ALTER TABLE \"{}\" ADD COLUMN {column} {definition}",
            table.replace('"', "\"\"")
        );
        sqlx::query(sqlx::AssertSqlSafe(alter_sql))
            .execute(&mut *conn)
            .await
            .with_context(|| format!("add {table}.{column}"))?;
    }
    Ok(())
}

async fn rebuild_identity_session_308_to_309(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    let has_auth_method: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('identity_session') \
         WHERE name = 'auth_method'",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe identity_session.auth_method column")?;
    let rows_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM identity_session")
        .fetch_one(&mut *conn)
        .await
        .context("count identity sessions before the rebuild")?;
    let extras: Vec<String> = sqlx::query_scalar(
        "SELECT sql FROM main.sqlite_master WHERE tbl_name = 'identity_session' \
         AND type IN ('index', 'trigger') AND sql IS NOT NULL",
    )
    .fetch_all(&mut *conn)
    .await
    .context("capture identity_session indexes and triggers")?;
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *conn)
        .await
        .context("begin the identity_session rebuild")?;
    let rebuilt = async {
        sqlx::query("DROP TABLE IF EXISTS identity_session_new")
            .execute(&mut *conn)
            .await
            .context("drop a crashed run's identity_session_new")?;
        sqlx::query(
            "CREATE TABLE identity_session_new ( \
               id TEXT PRIMARY KEY NOT NULL, \
               user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE, \
               token_digest TEXT NOT NULL UNIQUE, \
               auth_method TEXT NOT NULL DEFAULT 'email_code' \
                 CHECK (auth_method IN ('passkey', 'email_code')), \
               created_at TEXT NOT NULL, \
               last_seen_at TEXT NOT NULL, \
               revoked_at TEXT \
             )",
        )
        .execute(&mut *conn)
        .await
        .context("create identity_session_new")?;
        let copy_sql = if has_auth_method > 0 {
            "INSERT INTO identity_session_new \
             (id, user_id, token_digest, auth_method, created_at, last_seen_at, revoked_at) \
             SELECT id, user_id, token_digest, COALESCE(auth_method, 'email_code'), \
                    created_at, last_seen_at, revoked_at FROM identity_session"
        } else {
            // Pre-auth_method sessions were not tagged; treat them as
            // email-code sessions so the passkey-only protections stay
            // conservative.
            "INSERT INTO identity_session_new \
             (id, user_id, token_digest, auth_method, created_at, last_seen_at, revoked_at) \
             SELECT id, user_id, token_digest, 'email_code', \
                    created_at, last_seen_at, revoked_at FROM identity_session"
        };
        sqlx::query(copy_sql)
            .execute(&mut *conn)
            .await
            .context("copy identity sessions")?;
        sqlx::query("DROP TABLE identity_session")
            .execute(&mut *conn)
            .await
            .context("drop the old identity_session table")?;
        sqlx::query("ALTER TABLE identity_session_new RENAME TO identity_session")
            .execute(&mut *conn)
            .await
            .context("rename identity_session_new into place")?;
        for ddl in &extras {
            sqlx::query(sqlx::AssertSqlSafe(ddl.clone()))
                .execute(&mut *conn)
                .await
                .with_context(|| format!("replay identity_session DDL: {ddl}"))?;
        }
        sqlx::raw_sql(
            "CREATE INDEX IF NOT EXISTS idx_identity_session_user \
               ON identity_session(user_id); \
             CREATE INDEX IF NOT EXISTS idx_identity_session_digest \
               ON identity_session(token_digest);",
        )
        .execute(&mut *conn)
        .await
        .context("recreate identity_session indexes")?;
        let violations: Vec<(String, i64, String, i64)> =
            sqlx::query_as("PRAGMA foreign_key_check")
                .fetch_all(&mut *conn)
                .await
                .context("check foreign keys after the identity_session rebuild")?;
        if !violations.is_empty() {
            bail!("foreign key violations after the identity_session rebuild: {violations:?}");
        }
        let rows_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM identity_session")
            .fetch_one(&mut *conn)
            .await
            .context("count identity sessions after the rebuild")?;
        if rows_after != rows_before {
            bail!("identity_session rebuild lost rows: {rows_before} -> {rows_after}");
        }
        anyhow::Result::<()>::Ok(())
    }
    .await;
    match rebuilt {
        Ok(()) => {
            sqlx::query("COMMIT")
                .execute(&mut *conn)
                .await
                .context("commit the identity_session rebuild")?;
            Ok(())
        }
        Err(e) => {
            sqlx::query("ROLLBACK")
                .execute(&mut *conn)
                .await
                .context("roll back the failed identity_session rebuild")?;
            Err(e)
        }
    }
}

/// Repair databases first stamped 308 by commit 670a2b9b, whose
/// `void_cas_pin` lacked the per-deploy `owner` column/composite primary key
/// and whose `void_cas_usage` lacked the staged inventory columns. Probes the
/// live shape so fresh databases and already-healed ones are no-ops; runs on
/// every boot apply.
pub(crate) async fn heal_void_cas_gc_schema(conn: &mut SqliteConnection) -> sqlx::Result<()> {
    let usage_present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'void_cas_usage'",
    )
    .fetch_one(&mut *conn)
    .await?;
    if usage_present > 0 {
        let has_staged_blobs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('void_cas_usage') WHERE name = 'staged_blobs'",
        )
        .fetch_one(&mut *conn)
        .await?;
        if has_staged_blobs == 0 {
            sqlx::query(
                "ALTER TABLE void_cas_usage ADD COLUMN staged_blobs INTEGER NOT NULL DEFAULT 0",
            )
            .execute(&mut *conn)
            .await?;
        }
        let has_staged_bytes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('void_cas_usage') WHERE name = 'staged_bytes'",
        )
        .fetch_one(&mut *conn)
        .await?;
        if has_staged_bytes == 0 {
            sqlx::query(
                "ALTER TABLE void_cas_usage ADD COLUMN staged_bytes INTEGER NOT NULL DEFAULT 0",
            )
            .execute(&mut *conn)
            .await?;
        }
    }
    let pin_present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = 'void_cas_pin'",
    )
    .fetch_one(&mut *conn)
    .await?;
    if pin_present > 0 {
        let owner_pk: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('void_cas_pin') \
             WHERE name = 'owner' AND pk > 0",
        )
        .fetch_one(&mut *conn)
        .await?;
        if owner_pk == 0 {
            // SQLite cannot ALTER a primary key; pins are transient (cleared
            // by their deploy or expiry), so rebuild the table empty.
            let mut tx = sqlx::Connection::begin(&mut *conn).await?;
            sqlx::raw_sql(
                "DROP TABLE IF EXISTS void_cas_pin_new;
                 CREATE TABLE void_cas_pin_new (
                   object_key TEXT NOT NULL,
                   owner TEXT NOT NULL,
                   expires_at TEXT NOT NULL,
                   PRIMARY KEY (object_key, owner)
                 );
                 DROP TABLE void_cas_pin;
                 ALTER TABLE void_cas_pin_new RENAME TO void_cas_pin;",
            )
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_void_cas_pin_expires ON void_cas_pin(expires_at)",
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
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
        assert_eq!(
            counts(&mut conn).await,
            (2, 2, 1, 1, crate::schema_version::SCHEMA_VERSION)
        );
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
        assert_eq!(
            counts(&mut conn).await,
            (2, 2, 1, 1, crate::schema_version::SCHEMA_VERSION)
        );
    }

    /// The additive 301 → 302 step keeps the limit rows and adds both
    /// columns; running it twice (a crash before the stamp) is a no-op.
    #[tokio::test]
    async fn migrate_301_to_302_adds_limit_columns_and_keeps_rows() {
        let mut conn = memory_300().await;
        sqlx::raw_sql(
            "CREATE TABLE app_limit (
               app_id TEXT PRIMARY KEY NOT NULL,
               client_rpm INTEGER,
               app_rpm INTEGER,
               memory_mb INTEGER,
               sleep_after_s INTEGER,
               updated_at TEXT NOT NULL
             );
             INSERT INTO app_limit (app_id, client_rpm, app_rpm, memory_mb, sleep_after_s, updated_at)
             VALUES ('proj-1', 120, 300, 512, 900, '2026-01-01T00:00:00.000Z');
             PRAGMA main.user_version = 301;",
        )
        .execute(&mut conn)
        .await
        .expect("301 app_limit fixture");
        step_301_to_302(&mut conn).await.expect("first step");
        step_301_to_302(&mut conn).await.expect("re-run is a no-op");
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('app_limit') WHERE name IN ('cpu_max_percent', 'pids_max') ORDER BY name",
        )
        .fetch_all(&mut conn)
        .await
        .expect("columns");
        assert_eq!(
            columns,
            vec!["cpu_max_percent".to_string(), "pids_max".to_string()]
        );
        let kept: (i64, i64, i64) = sqlx::query_as(
            "SELECT client_rpm, memory_mb, sleep_after_s FROM app_limit WHERE app_id = 'proj-1'",
        )
        .fetch_one(&mut conn)
        .await
        .expect("row kept");
        assert_eq!(kept, (120, 512, 900));
    }

    /// The additive 302 → 303 step keeps deploy/build rows and adds the
    /// nullable measurement to both; a second run (a crash before the stamp)
    /// is a no-op and unmeasured rows stay NULL, never 0.
    #[tokio::test]
    async fn migrate_302_to_303_adds_build_stage_and_keeps_rows() {
        let mut conn = memory_300().await;
        sqlx::raw_sql(
            "CREATE TABLE deploy (
               id TEXT PRIMARY KEY NOT NULL,
               created_at TEXT NOT NULL
             );
             INSERT INTO deploy (id, created_at) VALUES ('dep-1', '2026-01-01T00:00:00.000Z');
             CREATE TABLE project_build (
               id TEXT PRIMARY KEY NOT NULL,
               created_at TEXT NOT NULL
             );
             INSERT INTO project_build (id, created_at) VALUES ('build-1', '2026-01-01T00:00:00.000Z');
             PRAGMA main.user_version = 302;",
        )
        .execute(&mut conn)
        .await
        .expect("302 deploy/build fixture");
        step_302_to_303(&mut conn).await.expect("first step");
        step_302_to_303(&mut conn).await.expect("re-run is a no-op");
        for table in ["deploy", "project_build"] {
            let columns: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT name FROM pragma_table_info('{table}') WHERE name = 'build_stage_ms'"
            )))
            .fetch_all(&mut conn)
            .await
            .expect("column");
            assert_eq!(columns, vec!["build_stage_ms".to_string()], "{table}");
        }
        let deploy: Option<i64> =
            sqlx::query_scalar("SELECT build_stage_ms FROM deploy WHERE id = 'dep-1'")
                .fetch_one(&mut conn)
                .await
                .expect("deploy row kept");
        assert_eq!(deploy, None, "an unmeasured deploy is NULL, never 0");
        let build: Option<i64> =
            sqlx::query_scalar("SELECT build_stage_ms FROM project_build WHERE id = 'build-1'")
                .fetch_one(&mut conn)
                .await
                .expect("project_build row kept");
        assert_eq!(build, None, "an unmeasured build is NULL, never 0");
    }

    #[tokio::test]
    async fn migrate_303_to_304_adds_target_fingerprint_and_is_rerunnable() {
        let mut conn = memory_300().await;
        sqlx::raw_sql(
            "CREATE TABLE target_deployment (id TEXT PRIMARY KEY NOT NULL); \
             PRAGMA main.user_version = 303;",
        )
        .execute(&mut conn)
        .await
        .expect("seed 303 target table");
        step_303_to_304_activated_config_fingerprint(&mut conn)
            .await
            .expect("first step");
        step_303_to_304_activated_config_fingerprint(&mut conn)
            .await
            .expect("re-run after a crash before the stamp");
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('target_deployment') \
             WHERE name = 'activated_config_fingerprint'",
        )
        .fetch_all(&mut conn)
        .await
        .expect("column");
        assert_eq!(
            columns,
            vec!["activated_config_fingerprint".to_string()],
            "the exact fingerprint column exists once"
        );
    }

    #[tokio::test]
    async fn migrate_304_to_305_creates_embargo_and_is_rerunnable() {
        let mut conn = memory_300().await;
        sqlx::raw_sql("PRAGMA main.user_version = 304;")
            .execute(&mut conn)
            .await
            .expect("stamp 304");
        step_304_to_305(&mut conn).await.expect("first step");
        step_304_to_305(&mut conn)
            .await
            .expect("re-run after a crash");
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('project_write_embargo')")
                .fetch_all(&mut conn)
                .await
                .expect("embargo columns");
        for column in [
            "kind",
            "generation",
            "operation_key",
            "phase",
            "abort_token",
        ] {
            assert!(
                columns.iter().any(|found| found == column),
                "missing {column}: {columns:?}"
            );
        }
    }

    #[tokio::test]
    async fn migrate_305_to_306_adds_upload_store_and_is_rerunnable() {
        let mut conn = memory_300().await;
        sqlx::raw_sql(
            "CREATE TABLE void_upload (
               token_digest TEXT PRIMARY KEY NOT NULL,
               project_id TEXT NOT NULL,
               kind TEXT NOT NULL,
               staging_id TEXT NOT NULL,
               name TEXT NOT NULL,
               blake3 TEXT,
               md5 TEXT,
               sha256 TEXT,
               size INTEGER NOT NULL,
               received INTEGER NOT NULL DEFAULT 0,
               received_size INTEGER,
               received_md5 TEXT,
               received_sha256 TEXT,
               created_at TEXT NOT NULL,
               expires_at TEXT NOT NULL
             );
             INSERT INTO void_upload (token_digest, project_id, kind, staging_id, name, sha256, size, created_at, expires_at)
             VALUES ('tok', 'app_1', 'worker', 'stg', 'index.js', 'aa', 4, '2026-01-01T00:00:00.000Z', '2026-01-01T00:30:00.000Z');
             PRAGMA main.user_version = 305;",
        )
        .execute(&mut conn)
        .await
        .expect("305 void_upload fixture");
        step_305_to_306(&mut conn).await.expect("first step");
        step_305_to_306(&mut conn)
            .await
            .expect("re-run after a crash before the stamp");
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('void_upload') WHERE name = 'store'",
        )
        .fetch_all(&mut conn)
        .await
        .expect("store column");
        assert_eq!(columns, vec!["store".to_string()]);
        let store: i64 =
            sqlx::query_scalar("SELECT store FROM void_upload WHERE token_digest = 'tok'")
                .fetch_one(&mut conn)
                .await
                .expect("legacy row keeps default");
        assert_eq!(store, 0, "existing upload rows remain legacy (store=0)");
    }

    #[tokio::test]
    async fn migrate_311_to_312_adds_workload_tables_and_widens_principal_kind() {
        let mut conn = SqliteConnection::connect("sqlite::memory:")
            .await
            .expect("memory db");
        // A 311-shaped principal table: the old kind CHECK, two rows, and
        // a grant referencing one — the rebuild must keep every row.
        sqlx::raw_sql(
            "CREATE TABLE principal (
               id TEXT PRIMARY KEY NOT NULL,
               kind TEXT NOT NULL DEFAULT 'operator' CHECK (kind IN ('operator', 'ci', 'agent', 'service')),
               display TEXT NOT NULL DEFAULT '',
               created_at TEXT NOT NULL,
               disabled_at TEXT
             );
             CREATE TABLE `grant` (
               id TEXT PRIMARY KEY NOT NULL,
               principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE
             );
             INSERT INTO principal (id, kind, display, created_at) \
             VALUES ('op-1', 'operator', 'ada', '2026-01-01T00:00:00.000Z'), \
                    ('ci-1', 'ci', 'deploy key', '2026-01-02T00:00:00.000Z');
             INSERT INTO `grant` (id, principal_id) VALUES ('g-1', 'ci-1');
             PRAGMA main.user_version = 311;",
        )
        .execute(&mut conn)
        .await
        .expect("311 fixture");
        step_311_to_312(&mut conn).await.expect("first step");
        step_311_to_312(&mut conn)
            .await
            .expect("re-run after a crash before the stamp");
        for table in ["workload_policies", "workload_jti"] {
            let present: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = '{table}'"
            )))
            .fetch_one(&mut conn)
            .await
            .expect("table");
            assert_eq!(present, 1, "{table} exists");
        }
        // The widened kind accepts a workload principal; old rows survive.
        sqlx::query(
            "INSERT INTO principal (id, kind, display, created_at) \
             VALUES ('wl-1', 'workload', 'workload:app1', '2026-01-03T00:00:00.000Z')",
        )
        .execute(&mut conn)
        .await
        .expect("workload principal");
        let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM principal ORDER BY id")
            .fetch_all(&mut conn)
            .await
            .expect("kinds");
        assert_eq!(kinds, vec!["ci", "operator", "workload"]);
    }

    #[tokio::test]
    async fn migrate_310_to_311_adds_workload_identity_columns_and_is_rerunnable() {
        let mut conn = memory_300().await;
        sqlx::raw_sql(
            "CREATE TABLE deploy (
               id TEXT PRIMARY KEY NOT NULL,
               created_at TEXT NOT NULL
             );
             INSERT INTO deploy (id, created_at) VALUES ('dep-1', '2026-01-01T00:00:00.000Z');
             PRAGMA main.user_version = 310;",
        )
        .execute(&mut conn)
        .await
        .expect("310 deploy fixture");
        step_310_to_311(&mut conn).await.expect("first step");
        step_310_to_311(&mut conn)
            .await
            .expect("re-run after a crash before the stamp");
        for column in [
            "workload_issuer",
            "workload_federated_issuer",
            "workload_subject",
        ] {
            let columns: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT name FROM pragma_table_info('deploy') WHERE name = '{column}'"
            )))
            .fetch_all(&mut conn)
            .await
            .expect("column");
            assert_eq!(columns, vec![column.to_string()], "{column}");
            let value: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT {column} FROM deploy WHERE id = 'dep-1'"
            )))
            .fetch_one(&mut conn)
            .await
            .expect("row kept");
            assert_eq!(value, None, "an older deploy records no identity");
        }
    }

    #[tokio::test]
    async fn migrate_309_to_310_adds_auth_time_columns_and_is_rerunnable() {
        let mut conn = SqliteConnection::connect("sqlite::memory:")
            .await
            .expect("memory db");
        sqlx::raw_sql(include_str!("../tests/fixtures/schema-308-origin-main.sql"))
            .execute(&mut conn)
            .await
            .expect("origin/main schema 308");
        sqlx::raw_sql(
            "CREATE TABLE identity_operator_code ( \
               id TEXT PRIMARY KEY NOT NULL, \
               code_digest TEXT NOT NULL UNIQUE, \
               principal_id TEXT NOT NULL, \
               identity_user_id TEXT NOT NULL, \
               origin TEXT NOT NULL, \
               created_at TEXT NOT NULL, \
               expires_at TEXT NOT NULL, \
               consumed_at TEXT \
             ); \
             CREATE TABLE identity_refresh_token ( \
               id TEXT PRIMARY KEY NOT NULL, \
               family_id TEXT NOT NULL, \
               token_digest TEXT NOT NULL UNIQUE, \
               client_id TEXT NOT NULL, \
               user_id TEXT NOT NULL, \
               scopes TEXT NOT NULL DEFAULT '[]', \
               created_at TEXT NOT NULL, \
               expires_at TEXT NOT NULL, \
               consumed_at TEXT, \
               revoked_at TEXT \
             ); \
             INSERT INTO principal (id, kind, display, created_at) \
             VALUES ('op-310', 'operator', 'Migrated 310', '2026-01-01T00:00:00.000Z'); \
             INSERT INTO auth_session (id, principal_id, token_digest, created_at, last_seen_at) \
             VALUES ('s-310', 'op-310', 'digest-310', \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');",
        )
        .execute(&mut conn)
        .await
        .expect("seed 309 rows");
        step_309_to_310(&mut conn).await.expect("first step");
        step_309_to_310(&mut conn)
            .await
            .expect("re-run after a crash before the stamp");
        for (table, column) in [
            ("identity_operator_code", "state_digest"),
            ("identity_operator_code", "auth_time"),
            ("auth_session", "auth_time"),
            ("oauth_code", "auth_time"),
            ("oauth_refresh_family", "auth_time"),
            ("identity_refresh_token", "auth_time"),
        ] {
            let info_sql =
                format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?");
            let present: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(info_sql))
                .bind(column)
                .fetch_one(&mut conn)
                .await
                .expect("column probe");
            assert_eq!(present, 1, "{table}.{column} exists");
        }
        let auth_time: i64 =
            sqlx::query_scalar("SELECT auth_time FROM auth_session WHERE id = 's-310'")
                .fetch_one(&mut conn)
                .await
                .expect("legacy session row");
        assert_eq!(auth_time, 0, "legacy sessions default to no assertion time");
    }

    #[tokio::test]
    async fn migrate_rejects_a_newer_version_with_no_step() {
        let mut conn = memory_300().await;
        let err = run(&mut conn, 313, 314)
            .await
            .expect_err("no 313->314 step");
        assert!(err.to_string().contains("no migration step"), "{err:#}");
        assert_eq!(counts(&mut conn).await.4, 300);
    }

    #[tokio::test]
    async fn migrate_308_to_309_runs_new_column_paths_from_origin_main_schema() {
        let mut conn = SqliteConnection::connect("sqlite::memory:")
            .await
            .expect("memory db");
        sqlx::raw_sql(include_str!("../tests/fixtures/schema-308-origin-main.sql"))
            .execute(&mut conn)
            .await
            .expect("origin/main schema 308");
        sqlx::raw_sql(
            "INSERT INTO principal (id, kind, display, created_at) \
             VALUES ('op-migrate', 'operator', 'Migrated', '2026-01-01T00:00:00.000Z'); \
             INSERT INTO `grant` (id, principal_id, label, token_digest, scopes, resource_type, created_at) \
             VALUES ('g-old', 'op-migrate', 'old manual', 'digest-old', '[\"project:read\"]', \
                     'instance', '2026-01-01T00:00:00.000Z'); \
             INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app-migrate', 'app-migrate', 'App', 'app-migrate', 'git-prefix', 'bucket', \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z'); \
             PRAGMA main.user_version = 308;",
        )
        .execute(&mut conn)
        .await
        .expect("seed 308 rows");
        crate::schema_version::apply(
            &mut conn,
            include_str!("../schema.sql"),
            crate::schema_version::SCHEMA_VERSION,
        )
        .await
        .expect("migrate 308 -> 309");
        let version: i64 = sqlx::query_scalar("PRAGMA main.user_version")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(version, crate::schema_version::SCHEMA_VERSION);
        let origin: String = sqlx::query_scalar("SELECT origin FROM `grant` WHERE id = 'g-old'")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(origin, "manual", "legacy grants default to manual");
        let app_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE id = 'app-migrate'")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(app_rows, 1);

        for (origin, label) in [
            ("oauth", "oauth test"),
            ("cli_login", "void cli login"),
            ("operator_session", "void operator session"),
        ] {
            let (meta, _bearer) = crate::authority::create_grant_with_origin(
                &mut conn,
                &crate::authority::NewGrant {
                    principal_id: "op-migrate".to_string(),
                    label: label.to_string(),
                    scopes: vec![crate::authority::Scope::ProjectRead],
                    resource: crate::authority::Resource::Instance,
                    expires_at: None,
                },
                origin,
            )
            .await
            .expect("mint migrated grant");
            let stored: String = sqlx::query_scalar("SELECT origin FROM `grant` WHERE id = ?")
                .bind(&meta.id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(stored, origin);
        }
        let revoked =
            crate::authority::operator::revoke_linked_human_grants(&mut conn, "op-migrate")
                .await
                .expect("revoke migrated non-manual grants");
        assert_eq!(revoked, 3);
        let manual_revoked: Option<String> =
            sqlx::query_scalar("SELECT revoked_at FROM `grant` WHERE id = 'g-old'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert!(manual_revoked.is_none(), "manual grant survives revocation");

        sqlx::raw_sql(
            "INSERT INTO identity_user (id, email, email_verified, username, name, created_at, updated_at) \
             VALUES ('u-migrate', 'migrated@example.com', 1, '', 'Migrated', \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let (_sid, _token) = crate::identity::store::create_session(
            &mut conn,
            "u-migrate",
            crate::identity::store::AUTH_PASSKEY,
        )
        .await
        .expect("create Noite ID session");
        sqlx::query(
            "INSERT INTO identity_session (id, user_id, token_digest, created_at, last_seen_at) \
             VALUES ('s-default', 'u-migrate', 'digest-default', \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .execute(&mut conn)
        .await
        .expect("insert session relying on default");
        let method: String =
            sqlx::query_scalar("SELECT auth_method FROM identity_session WHERE id = 's-default'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(method, "email_code", "schema default is email_code");
    }

    #[tokio::test]
    async fn migrate_308_to_309_rebuilds_legacy_identity_session_shapes() {
        let mut conn = SqliteConnection::connect("sqlite::memory:")
            .await
            .expect("memory db");
        sqlx::raw_sql(
            "CREATE TABLE principal (
               id TEXT PRIMARY KEY NOT NULL,
               kind TEXT NOT NULL DEFAULT 'operator',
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
               resource_type TEXT NOT NULL,
               project_id TEXT,
               target_id TEXT,
               expires_at TEXT,
               revoked_at TEXT,
               created_at TEXT NOT NULL
             );
             CREATE TABLE identity_user (
               id TEXT PRIMARY KEY NOT NULL,
               email TEXT NOT NULL DEFAULT '',
               email_verified INTEGER NOT NULL DEFAULT 0,
               username TEXT NOT NULL DEFAULT '',
               name TEXT NOT NULL DEFAULT '',
               disabled_at TEXT,
               created_at TEXT NOT NULL,
               updated_at TEXT NOT NULL
             );
             CREATE TABLE identity_session (
               id TEXT PRIMARY KEY NOT NULL,
               user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
               token_digest TEXT NOT NULL UNIQUE,
               created_at TEXT NOT NULL,
               last_seen_at TEXT NOT NULL,
               revoked_at TEXT
             );
             CREATE INDEX idx_identity_session_user ON identity_session(user_id);
             INSERT INTO principal (id, kind, display, created_at) \
               VALUES ('op-legacy', 'operator', 'Legacy', '2026-01-01T00:00:00.000Z');
             INSERT INTO `grant` (id, principal_id, label, token_digest, scopes, resource_type, created_at) \
               VALUES ('g-legacy', 'op-legacy', 'legacy', 'digest-legacy', '[]', 'instance', \
                       '2026-01-01T00:00:00.000Z');
             INSERT INTO identity_user (id, email, email_verified, username, name, created_at, updated_at) \
               VALUES ('u-legacy', 'legacy@example.com', 1, '', 'Legacy', \
                       '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
             INSERT INTO identity_session (id, user_id, token_digest, created_at, last_seen_at) \
               VALUES ('s-legacy', 'u-legacy', 'digest-session', \
                       '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
             PRAGMA main.user_version = 308;",
        )
        .execute(&mut conn)
        .await
        .expect("legacy 308 fixture");
        step_308_to_309(&mut conn).await.expect("first step");
        step_308_to_309(&mut conn)
            .await
            .expect("re-run after a crash before the stamp");
        let default: Option<Option<String>> = sqlx::query_scalar(
            "SELECT dflt_value FROM pragma_table_info('identity_session') \
             WHERE name = 'auth_method'",
        )
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        assert!(
            default
                .as_ref()
                .and_then(|value| value.as_deref())
                .is_some_and(|value| value.trim_matches('\'') == "email_code"),
            "{default:?}"
        );
        let method: String =
            sqlx::query_scalar("SELECT auth_method FROM identity_session WHERE id = 's-legacy'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(method, "email_code");
        let index: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM main.sqlite_master \
             WHERE type = 'index' AND name = 'idx_identity_session_user'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(index, 1);
        let origin: String = sqlx::query_scalar("SELECT origin FROM `grant` WHERE id = 'g-legacy'")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(origin, "manual");
        let fks: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(fks, 1, "foreign keys restored after the rebuild");

        // An existing auth_method column defaulting to `passkey` is rebuilt
        // without changing stored passkey values.
        let mut conn2 = SqliteConnection::connect("sqlite::memory:")
            .await
            .expect("memory db 2");
        sqlx::raw_sql(
            "CREATE TABLE identity_user (
               id TEXT PRIMARY KEY NOT NULL,
               email TEXT NOT NULL DEFAULT '',
               email_verified INTEGER NOT NULL DEFAULT 0,
               username TEXT NOT NULL DEFAULT '',
               name TEXT NOT NULL DEFAULT '',
               disabled_at TEXT,
               created_at TEXT NOT NULL,
               updated_at TEXT NOT NULL
             );
             CREATE TABLE identity_session (
               id TEXT PRIMARY KEY NOT NULL,
               user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
               token_digest TEXT NOT NULL UNIQUE,
               auth_method TEXT NOT NULL DEFAULT 'passkey'
                 CHECK (auth_method IN ('passkey', 'email_code')),
               created_at TEXT NOT NULL,
               last_seen_at TEXT NOT NULL,
               revoked_at TEXT
             );
             INSERT INTO identity_user (id, email, email_verified, username, name, created_at, updated_at) \
               VALUES ('u-old', 'old@example.com', 1, '', 'Old', \
                       '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
             INSERT INTO identity_session (id, user_id, token_digest, auth_method, created_at, last_seen_at) \
               VALUES ('s-old', 'u-old', 'digest-old-session', 'passkey', \
                       '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
             PRAGMA main.user_version = 308;",
        )
        .execute(&mut conn2)
        .await
        .expect("old passkey-default fixture");
        step_308_to_309(&mut conn2).await.expect("step old default");
        step_308_to_309(&mut conn2)
            .await
            .expect("re-run old default step");
        let preserved: String =
            sqlx::query_scalar("SELECT auth_method FROM identity_session WHERE id = 's-old'")
                .fetch_one(&mut conn2)
                .await
                .unwrap();
        assert_eq!(preserved, "passkey");
        let default2: Option<Option<String>> = sqlx::query_scalar(
            "SELECT dflt_value FROM pragma_table_info('identity_session') \
             WHERE name = 'auth_method'",
        )
        .fetch_optional(&mut conn2)
        .await
        .unwrap();
        assert!(
            default2
                .as_ref()
                .and_then(|value| value.as_deref())
                .is_some_and(|value| value.trim_matches('\'') == "email_code"),
            "{default2:?}"
        );
    }

    #[tokio::test]
    async fn migrate_307_to_308_creates_void_cas_tables_and_is_rerunnable() {
        let mut conn = memory_300().await;
        step_307_to_308(&mut conn).await.expect("first step");
        step_307_to_308(&mut conn)
            .await
            .expect("re-run after a crash before the stamp");
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name IN ('void_deployment_blob','void_cas_pin','void_cas_usage',\
                          'void_cas_gc_hour','void_cas_gc_state') ORDER BY name",
        )
        .fetch_all(&mut conn)
        .await
        .expect("CAS GC tables");
        assert_eq!(
            tables,
            vec![
                "void_cas_gc_hour".to_string(),
                "void_cas_gc_state".to_string(),
                "void_cas_pin".to_string(),
                "void_cas_usage".to_string(),
                "void_deployment_blob".to_string(),
            ]
        );
    }

    /// 312 → 313 adds the nullable check-script columns to `project_build`:
    /// pre-313 rows keep their values and read as no script (both NULL), and
    /// a crash between the ALTER and the stamp re-runs cleanly.
    #[tokio::test]
    async fn migrate_312_to_313_adds_check_script_columns_and_is_rerunnable() {
        let mut conn = memory_300().await;
        sqlx::raw_sql(
            "CREATE TABLE project_build (
               id TEXT PRIMARY KEY NOT NULL,
               status TEXT NOT NULL,
               log TEXT NOT NULL DEFAULT ''
             );
             INSERT INTO project_build (id, status, log) VALUES ('build-1', 'success', 'ok');
             PRAGMA main.user_version = 312;",
        )
        .execute(&mut conn)
        .await
        .expect("312 build fixture");
        step_312_to_313(&mut conn).await.expect("first step");
        step_312_to_313(&mut conn).await.expect("re-run is a no-op");
        let (name, status): (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT script_name, script_status FROM project_build WHERE id = 'build-1'",
        )
        .fetch_one(&mut conn)
        .await
        .expect("old row kept with NULL script columns");
        assert_eq!((name, status), (None, None));
        // The fresh-schema CHECK still rejects an unknown outcome.
        let bad = sqlx::query(
            "INSERT INTO project_build (id, status, script_name, script_status) \
             VALUES ('build-2', 'success', 'verify', 'bogus')",
        )
        .execute(&mut conn)
        .await;
        assert!(bad.is_err(), "unknown script_status must fail the CHECK");
    }

    #[tokio::test]
    async fn migrate_306_to_307_adds_build_log_seq_base_and_is_rerunnable() {
        let mut conn = memory_300().await;
        sqlx::raw_sql(
            "CREATE TABLE project_build (
               id TEXT PRIMARY KEY NOT NULL,
               log_truncated INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO project_build (id, log_truncated) VALUES ('build-1', 1);
             PRAGMA main.user_version = 305;",
        )
        .execute(&mut conn)
        .await
        .expect("305 build fixture");
        step_306_to_307(&mut conn).await.expect("first step");
        step_306_to_307(&mut conn).await.expect("re-run is a no-op");
        let base: i64 =
            sqlx::query_scalar("SELECT log_seq_base FROM project_build WHERE id = 'build-1'")
                .fetch_one(&mut conn)
                .await
                .expect("row kept with default base");
        assert_eq!(base, 0);
    }

    #[tokio::test]
    async fn migrate_leaves_fk_enforcement_on() {
        let mut conn = memory_300().await;
        run(&mut conn, 300, 302).await.expect("migrate");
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

    /// A database already stamped 308 with the old 670a2b9b CAS shapes
    /// (pin without owner/composite PK, usage without staged columns) is
    /// healed on boot apply: staged columns are ALTERed in preserving rows,
    /// and the transient pin table is rebuilt so the composite PK accepts
    /// two owners for one key.
    #[tokio::test]
    async fn heal_old_308_void_cas_shapes() {
        let mut conn = memory_300().await;
        sqlx::raw_sql(
            "CREATE TABLE void_cas_pin (
               object_key TEXT PRIMARY KEY NOT NULL,
               expires_at TEXT NOT NULL
             );
             INSERT INTO void_cas_pin (object_key, expires_at) \
               VALUES ('stale-key', '2099-01-01T00:00:00.000Z');
             CREATE TABLE void_cas_usage (
               project_id TEXT PRIMARY KEY NOT NULL,
               blobs INTEGER NOT NULL DEFAULT 0,
               bytes INTEGER NOT NULL DEFAULT 0,
               deleted_blobs INTEGER NOT NULL DEFAULT 0,
               deleted_bytes INTEGER NOT NULL DEFAULT 0,
               updated_at TEXT NOT NULL
             );
             INSERT INTO void_cas_usage \
               (project_id, blobs, bytes, deleted_blobs, deleted_bytes, updated_at) \
               VALUES ('app', 5, 7, 1, 2, '2026-01-01T00:00:00.000Z');
             PRAGMA main.user_version = 308;",
        )
        .execute(&mut conn)
        .await
        .expect("old 308 fixture");
        crate::schema_version::apply(
            &mut conn,
            include_str!("../schema.sql"),
            crate::schema_version::SCHEMA_VERSION,
        )
        .await
        .expect("boot apply heals old 308");

        let pin_cols: Vec<(String, i64)> =
            sqlx::query_as("SELECT name, pk FROM pragma_table_info('void_cas_pin')")
                .fetch_all(&mut conn)
                .await
                .expect("pin columns");
        assert!(
            pin_cols
                .iter()
                .any(|(name, pk)| name == "object_key" && *pk > 0),
            "{pin_cols:?}"
        );
        assert!(
            pin_cols.iter().any(|(name, pk)| name == "owner" && *pk > 0),
            "owner is part of the composite PK: {pin_cols:?}"
        );
        let old_pins: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM void_cas_pin")
            .fetch_one(&mut conn)
            .await
            .expect("old pins cleared");
        assert_eq!(old_pins, 0, "transient old pins are rebuilt empty");
        sqlx::query(
            "INSERT INTO void_cas_pin (object_key, owner, expires_at) VALUES \
             ('same-key', 'owner-a', '2099-01-01T00:00:00.000Z'), \
             ('same-key', 'owner-b', '2099-01-01T00:00:00.000Z')",
        )
        .execute(&mut conn)
        .await
        .expect("composite PK accepts two owners");

        let usage: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT blobs, bytes, staged_blobs, staged_bytes FROM void_cas_usage \
             WHERE project_id = 'app'",
        )
        .fetch_one(&mut conn)
        .await
        .expect("usage row preserved");
        assert_eq!(usage, (5, 7, 0, 0));
    }
}
