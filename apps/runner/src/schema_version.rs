//! The runner database's schema stamp: fresh baseline plus ordered forward
//! steps.
//!
//! `schema.sql` is the complete shape of a fresh database, applied on every
//! boot. Farol Core (0.3.0) was a clean break: there is no upgrade from any
//! pre-0.3 release, so stamps below 300 are refused, never reshaped. From
//! 300 on, each release appends at most one ordered step in `migrate.rs`
//! (the current steps: 300 → 301 widens `principal.kind` for the `service`
//! principal; 301 → 302 adds `app_limit.cpu_max_percent` and
//! `app_limit.pids_max`; 305 → 306 adds `void_upload.store`, 306 → 307 adds
//! `project_build.log_seq_base`, 307 → 308 adds the Void CAS GC tables, 308 →
//! 309 adds `grant.origin` and changes `identity_session.auth_method`'s
//! default to `email_code`; 309 → 310 adds passkey `auth_time` columns to
//! the operator hand-off, runner session, OAuth code/refresh-family and
//! Noite ID refresh-token tables plus the hand-off state digest on operator
//! codes); boot runs every
//! step from the stored stamp up to
//! this build's stamp, then applies `schema.sql` and stamps the new version. A
//! database stamped by a newer build is refused with a distinct message:
//! its fix is the matching image or a pre-upgrade backup, never volume
//! removal.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{bail, Context};
use sqlx::{sqlite::SqliteConnectOptions, ConnectOptions, SqliteConnection};

/// Version a database has after this build boots it. It must not collide
/// with any pre-0.3 stamp: the 0.2 baseline sat at 200, so the fresh v2
/// baseline starts at 300, 301 widens `principal.kind` for the `service`
/// principal, 302 adds the per-project CPU and pids caps to `app_limit`, and
/// 303 adds the nullable `build_stage_ms` builder-stage measurement to
/// `deploy` and `project_build`, 304 adds the exact activated-config
/// fingerprint to `target_deployment`, 305 adds the transfer write-embargo
/// row, 306 adds the `void_upload.store` flag, 307 adds
/// `project_build.log_seq_base` for stable build-log seqs across tail
/// truncation, 308 adds the Void CAS GC tables (`void_deployment_blob`,
/// `void_cas_pin`, `void_cas_usage`, `void_cas_gc_hour`, `void_cas_gc_state`),
/// 309 adds `grant.origin` and changes `identity_session.auth_method`'s
/// default to `email_code`, 310 adds passkey `auth_time` columns to the
/// operator hand-off, runner session, OAuth code/refresh-family and Noite ID
/// refresh-token tables plus the hand-off state digest on operator codes,
/// and 311 adds the workload identity columns (`workload_issuer`,
/// `workload_federated_issuer`, `workload_subject`) to `deploy`, and 312
/// adds the `workload` principal kind plus the workload trust tables
/// (`workload_policies`, `workload_jti`), and 313 adds the optional
/// post-build check script columns (`script_name`, `script_status`) to
/// `project_build` (see `migrate.rs`).
pub const SCHEMA_VERSION: i64 = 313;

/// The first stamp with a forward step: anything populated at or above it
/// (but below this build) migrates; anything populated below it is pre-0.3
/// lineage and refuses.
pub const MIGRATION_BASELINE: i64 = 300;

/// The refusal text for pre-0.3 lineage: back the data up, wipe, reinstall.
/// `docker/doctor.sh` matches this marker in the boot logs.
pub const PRE_03_REFUSAL: &str = "refusing to start: this database was written by a Noite release \
    before 0.3.0 and cannot be upgraded. Back it up if you need it, wipe the data \
    volume and the bucket prefix (or use an empty bucket), then install fresh.";

/// What boot must do about the database it found.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// A fresh empty database, or one already at this build's stamp: apply
    /// `schema.sql`, then stamp.
    Apply,
    /// A populated database stamped at or above [`MIGRATION_BASELINE`] but
    /// below this build: run each `migrate.rs` step from `from` up to this
    /// build, then apply `schema.sql` and stamp.
    Migrate { from: i64 },
    /// Pre-0.3 lineage: refused, never reshaped.
    Legacy { found: i64 },
    /// Stamped newer than this binary: refuse to boot.
    TooNew { found: i64 },
}

/// `stored` is `user_version`; `populated` says the database already has
/// tables. The current stamp and fresh databases apply the schema directly;
/// populated databases at or above the migration baseline run their forward
/// steps first. Everything populated below the baseline is pre-0.3 lineage
/// and refuses — an unstamped database with tables predates versioning
/// entirely — and everything above this build was written by a newer build.
pub fn plan(stored: i64, populated: bool, latest: i64) -> Plan {
    if stored > latest {
        return Plan::TooNew { found: stored };
    }
    if stored == latest || (stored == 0 && !populated) {
        return Plan::Apply;
    }
    if stored >= MIGRATION_BASELINE && populated {
        return Plan::Migrate { from: stored };
    }
    Plan::Legacy { found: stored }
}

/// Hold the local volume for the lifetime of the daemon. A second runner
/// must fail here, before it can restore or claim the bucket snapshot.
pub fn lock_volume(database_url: &str) -> anyhow::Result<File> {
    let options: SqliteConnectOptions = database_url.parse()?;
    let path = options.get_filename();
    anyhow::ensure!(
        path.as_os_str() != ":memory:",
        "runner requires a database file"
    );
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let uid = unsafe { libc::geteuid() };
    let meta = fs::symlink_metadata(dir)?;
    anyhow::ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o022 == 0,
        "runner database directory must be owned by this user and not writable by others"
    );
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".noite-runner.lock"))?;
    let meta = lock.metadata()?;
    anyhow::ensure!(
        meta.is_file() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "unsafe runner volume lock"
    );
    lock.try_lock()
        .context("another runner is using this data volume")?;
    for db in [path.to_path_buf(), dir.join("metrics.sqlite")] {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut filename = db.as_os_str().to_os_string();
            filename.push(suffix);
            match fs::symlink_metadata(filename) {
                Ok(meta) => anyhow::ensure!(
                    meta.is_file() && meta.uid() == uid && meta.mode() & 0o022 == 0,
                    "runner database or its sidecar is not owned and write-protected"
                ),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(lock)
}

/// Refuse an incompatible file before enabling WAL or attaching metrics.
/// Missing files are initialized normally.
pub async fn check_existing(database_url: &str) -> anyhow::Result<()> {
    let options: SqliteConnectOptions = database_url.parse()?;
    if options.get_filename().as_os_str() == ":memory:"
        || !tokio::fs::try_exists(options.get_filename()).await?
    {
        return Ok(());
    }
    let mut conn = options
        .read_only(true)
        .create_if_missing(false)
        .connect()
        .await?;
    validate(&mut conn, SCHEMA_VERSION).await?;
    Ok(())
}

async fn validate(conn: &mut SqliteConnection, latest: i64) -> anyhow::Result<(i64, bool)> {
    let stored: i64 = sqlx::query_scalar("PRAGMA main.user_version")
        .fetch_one(&mut *conn)
        .await
        .context("read schema version")?;
    let populated: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name NOT GLOB 'sqlite_*')",
    )
    .fetch_one(&mut *conn)
    .await
    .context("probe database")?;
    match plan(stored, populated, latest) {
        Plan::Legacy { .. } => bail!("{PRE_03_REFUSAL}"),
        Plan::TooNew { found } => bail!(
            "refusing to start: this database was written by a newer Noite release \
             (schema version {found}; this image only understands up to {latest}). Install the image matching that \
             schema version, or restore a backup taken before the upgrade. Downgrading across a \
             schema change is not supported."
        ),
        // `Apply` and `Migrate` both proceed: `apply` runs the forward steps
        // for `Migrate` before the schema apply.
        Plan::Apply | Plan::Migrate { .. } => Ok((stored, populated)),
    }
}

/// Apply the schema after accepting the database lineage: fresh and current
/// databases take the schema directly; a database on an older supported
/// stamp runs each forward step in `migrate.rs` first (snapshot included),
/// then the same schema apply adds whatever the steps did not and stamps
/// the new version.
///
/// Requires a connection with no open transaction: the steps manage their
/// own transactions and pragma state (see `migrate::run`).
pub async fn apply(
    conn: &mut SqliteConnection,
    schema_sql: &'static str,
    latest: i64,
) -> anyhow::Result<()> {
    let (stored, populated) = validate(conn, latest).await?;
    if let Plan::Migrate { from } = plan(stored, populated, latest) {
        crate::migrate::run(conn, from, latest).await?;
    }
    sqlx::raw_sql(schema_sql)
        .execute(&mut *conn)
        .await
        .context("apply schema")?;
    crate::migrate::heal_void_cas_gc_schema(conn)
        .await
        .context("heal Void CAS GC schema")?;
    // PRAGMA takes no bind parameters; `latest` is a constant integer.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "PRAGMA main.user_version = {latest}"
    )))
    .execute(&mut *conn)
    .await
    .context("stamp schema version")?;
    if stored != latest {
        tracing::info!(from = stored, to = latest, "runner database schema stamped");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{Connection, SqliteConnection};

    const BASELINE: &str = "CREATE TABLE IF NOT EXISTS app (id TEXT PRIMARY KEY, slug TEXT);";

    async fn memory() -> SqliteConnection {
        SqliteConnection::connect("sqlite::memory:")
            .await
            .expect("memory db")
    }

    async fn version(conn: &mut SqliteConnection) -> i64 {
        sqlx::query_scalar("PRAGMA main.user_version")
            .fetch_one(conn)
            .await
            .expect("user_version")
    }

    #[tokio::test]
    async fn fresh_database_gets_the_shape_and_the_fresh_stamp() {
        let mut conn = memory().await;
        apply(&mut conn, BASELINE, SCHEMA_VERSION)
            .await
            .expect("apply");
        assert_eq!(version(&mut conn).await, SCHEMA_VERSION);
        let tables: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM main.sqlite_master WHERE name = 'app'")
                .fetch_one(&mut conn)
                .await
                .expect("tables");
        assert_eq!(tables, 1);
    }

    #[tokio::test]
    async fn this_build_reboots_cleanly() {
        let mut conn = memory().await;
        apply(&mut conn, BASELINE, SCHEMA_VERSION)
            .await
            .expect("first boot");
        apply(&mut conn, BASELINE, SCHEMA_VERSION)
            .await
            .expect("second boot");
        assert_eq!(version(&mut conn).await, SCHEMA_VERSION);
    }

    #[test]
    fn planning() {
        // Fresh: schema.sql builds it, nothing else runs.
        assert_eq!(plan(0, false, SCHEMA_VERSION), Plan::Apply);
        // This build: nothing to run.
        assert_eq!(plan(SCHEMA_VERSION, true, SCHEMA_VERSION), Plan::Apply);
        // The previous release stamp migrates forward.
        assert_eq!(
            plan(MIGRATION_BASELINE, true, SCHEMA_VERSION),
            Plan::Migrate {
                from: MIGRATION_BASELINE
            }
        );
        // The 0.2 baseline (200) is pre-0.3 lineage: refused, never migrated.
        assert_eq!(plan(200, true, SCHEMA_VERSION), Plan::Legacy { found: 200 });
        // Anything between the 0.2 baseline and the migration baseline
        // refuses too: the forward path starts at 300.
        assert_eq!(plan(201, true, SCHEMA_VERSION), Plan::Legacy { found: 201 });
        assert_eq!(
            plan(MIGRATION_BASELINE - 1, true, SCHEMA_VERSION),
            Plan::Legacy {
                found: MIGRATION_BASELINE - 1
            }
        );
        // A beta stamp is refused, never migrated.
        assert_eq!(plan(107, true, SCHEMA_VERSION), Plan::Legacy { found: 107 });
        // A pre-compaction alpha stamp is refused, never migrated.
        assert_eq!(plan(16, true, SCHEMA_VERSION), Plan::Legacy { found: 16 });
        // An unstamped database with tables predates versioning.
        assert_eq!(plan(0, true, SCHEMA_VERSION), Plan::Legacy { found: 0 });
        // A newer build is refused — including, for an older binary, this
        // very stamp (downgrade across a schema change is not supported).
        assert_eq!(
            plan(SCHEMA_VERSION + 1, true, SCHEMA_VERSION),
            Plan::TooNew {
                found: SCHEMA_VERSION + 1
            }
        );
        assert_eq!(
            plan(SCHEMA_VERSION, true, SCHEMA_VERSION - 1),
            Plan::TooNew {
                found: SCHEMA_VERSION
            }
        );
    }

    #[tokio::test]
    async fn a_0_2_stamp_is_refused_untouched() {
        let mut conn = memory().await;
        sqlx::raw_sql(
            "CREATE TABLE app (id TEXT PRIMARY KEY, slug TEXT); \
             INSERT INTO app VALUES ('a', 'b'); \
             PRAGMA main.user_version = 200;",
        )
        .execute(&mut conn)
        .await
        .expect("seed a 0.2 database with user data");
        let err = apply(&mut conn, BASELINE, SCHEMA_VERSION)
            .await
            .expect_err("refused");
        let text = format!("{err:#}");
        assert!(text.contains("before 0.3.0"), "{text}");
        assert!(text.contains("cannot be upgraded"), "{text}");
        assert!(
            text.contains("wipe the data volume and the bucket prefix"),
            "{text}"
        );
        // The refusal landed before any mutating statement: the stamp and
        // the seeded row are exactly as the 0.2 release left them.
        assert_eq!(version(&mut conn).await, 200);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM main.app")
            .fetch_one(&mut conn)
            .await
            .expect("rows");
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn an_unstamped_database_with_tables_is_refused_untouched() {
        let mut conn = memory().await;
        sqlx::raw_sql("CREATE TABLE pre_versioned_project (id TEXT PRIMARY KEY);")
            .execute(&mut conn)
            .await
            .expect("seed an unstamped database with tables");
        let err = apply(&mut conn, BASELINE, SCHEMA_VERSION)
            .await
            .expect_err("refused");
        let text = format!("{err:#}");
        assert!(text.contains("before 0.3.0"), "{text}");
        assert!(
            text.contains("wipe the data volume and the bucket prefix"),
            "{text}"
        );
        assert_eq!(version(&mut conn).await, 0);
    }

    #[tokio::test]
    async fn incompatible_volume_never_creates_metrics_or_changes_journal_mode() {
        let dir = std::env::temp_dir().join(format!("noite-lineage-{}", crate::models::new_id()));
        tokio::fs::create_dir(&dir).await.unwrap();
        let path = dir.join("noite.sqlite");
        let url = format!("sqlite:{}?mode=rwc", path.display());
        let mut old = SqliteConnection::connect(&url).await.unwrap();
        sqlx::raw_sql("CREATE TABLE app(id TEXT); PRAGMA main.user_version = 200;")
            .execute(&mut old)
            .await
            .unwrap();
        old.close().await.unwrap();
        let before = tokio::fs::read(&path).await.unwrap();
        let err = crate::db::connect(&url).await.unwrap_err();
        assert!(err.to_string().contains(PRE_03_REFUSAL));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), before);
        assert!(!dir.join("metrics.sqlite").exists());
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[test]
    fn volume_rejects_a_second_owner_and_symlinked_database_files() {
        let dir =
            std::env::temp_dir().join(format!("noite-volume-owner-{}", crate::models::new_id()));
        let path = dir.join("noite.sqlite");
        let url = format!("sqlite:{}?mode=rwc", path.display());
        let first = lock_volume(&url).unwrap();
        let refused = lock_volume(&url).unwrap_err();
        assert!(refused.to_string().contains("another runner"));
        drop(first);
        assert!(lock_volume(&url).is_ok());

        std::os::unix::fs::symlink(dir.join("missing"), &path).unwrap();
        let refused = lock_volume(&url).unwrap_err();
        assert!(refused.to_string().contains("sidecar"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_newer_stamp_is_refused_untouched() {
        let newer = SCHEMA_VERSION + 1;
        let mut conn = memory().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE app (id TEXT PRIMARY KEY); PRAGMA main.user_version = {newer};"
        )))
        .execute(&mut conn)
        .await
        .expect("seed a newer database");
        let err = apply(&mut conn, BASELINE, SCHEMA_VERSION)
            .await
            .expect_err("refused");
        let text = format!("{err:#}");
        assert!(text.contains("newer Noite release"), "{text}");
        // Newer good data must never be told to wipe: the fix is the matching
        // image or a pre-upgrade backup (wipe advice lives only in the
        // pre-0.3 refusal). Fails on the old text, which wiped.
        assert!(
            !text.contains("wipe the data volume and the bucket prefix"),
            "{text}"
        );
        assert!(text.contains("Install the image matching"), "{text}");
        assert_eq!(version(&mut conn).await, newer);
    }
}
