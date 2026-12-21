//! The complete shape of these tables lives in `schema.sql` (applied at
//! boot); these `CREATE TABLE IF NOT EXISTS` statements are the boot's own
//! application of that shape, run once at boot via `db::ensure_boot_schema`
//! next to the other per-request schemas. Nothing here ALTERs: 0.3 is
//! unreleased, so tables take their final shape on a fresh install.
use sqlx::SqlitePool;

/// Idempotent schema for the Void spike. Runs once at boot via
/// `db::ensure_boot_schema`; test harnesses call that instead of this.
pub async fn apply_schema(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    // One browser-login attempt: the approval request the login page shows,
    // approved once by the operator, then exchanged once for a grant.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_login (
            request_id TEXT PRIMARY KEY,
            code_digest TEXT NOT NULL,
            revealed_code TEXT NOT NULL,
            cli_state TEXT NOT NULL,
            code_challenge TEXT NOT NULL,
            principal_id TEXT,
            scopes_json TEXT,
            resource_type TEXT,
            project_id TEXT,
            target_id TEXT,
            approved INTEGER NOT NULL DEFAULT 0,
            consumed INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            expires_at TEXT NOT NULL DEFAULT '',
            parent_grant_id TEXT,
            grant_expires_at TEXT
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_upload (
            token_digest TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            store INTEGER NOT NULL DEFAULT 0,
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
        )",
    )
    .execute(pool)
    .await?;
    // Upload batch ids issued by `store: true` worker-upload-urls requests:
    // finalize must name a live staging row belonging to the same project, so
    // a `workerInput.id` from another project or an arbitrary UUID is refused
    // even when every declared hash is already in the project's module store.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_worker_store_staging (
            staging_id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            expires_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    // The deploy event stream per deployment: the POST handler streams new
    // rows live, the poll endpoint pages them. 1-based `seq` per
    // deployment, matching the CLI's observation contract.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_deploy_event (
            deployment_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            event_json TEXT NOT NULL,
            PRIMARY KEY (deployment_id, seq)
        )",
    )
    .execute(pool)
    .await?;
    // Projects created through the Void contract: upload-sourced, no git
    // remote. Only these accept Void uploads; git-sourced projects are
    // refused with a clear message.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_project (app_id TEXT PRIMARY KEY, created_at TEXT NOT NULL)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS project_protection (
            app_id TEXT PRIMARY KEY NOT NULL,
            protected INTEGER NOT NULL DEFAULT 0,
            allowed_groups_json TEXT NOT NULL DEFAULT '[]',
            updated_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS project_access_state (
            state_digest TEXT PRIMARY KEY NOT NULL,
            project_id TEXT NOT NULL,
            host TEXT NOT NULL,
            client_ip TEXT NOT NULL DEFAULT '',
            return_to TEXT NOT NULL,
            expires_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    // Uploaded-deployment metadata the target row cannot carry: the
    // client-reported SHA (null when the tree was dirty), the canonical
    // manifest, its digest, and the asset manifest for preflight dedupe.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_deployment_meta (
            deployment_id TEXT PRIMARY KEY,
            client_sha TEXT,
            synthetic_sha TEXT NOT NULL,
            manifest_json TEXT NOT NULL,
            artifact_digest TEXT NOT NULL,
            asset_manifest_json TEXT NOT NULL,
            created_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    // The deployment's original sources (Worker source-map source text),
    // retained separately from the Worker bundle in the module CAS so later
    // security scans can read them. 1.15 store deploys record one row per
    // deployment here; the blob itself is in the project's module store at
    // `void-uploads/cas/w/{project_id}/{sha256}`.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_original_sources (
            deployment_id TEXT PRIMARY KEY,
            sha256 TEXT NOT NULL,
            size INTEGER NOT NULL,
            created_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_deployment_blob (
            deployment_id TEXT NOT NULL,
            project_id TEXT NOT NULL,
            object_key TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (deployment_id, object_key)
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_void_deployment_blob_key ON void_deployment_blob(object_key)",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_void_upload_expires ON void_upload(expires_at)")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_void_worker_store_staging_expires ON void_worker_store_staging(expires_at)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_cas_pin (
            object_key TEXT NOT NULL,
            owner TEXT NOT NULL,
            expires_at TEXT NOT NULL,
            PRIMARY KEY (object_key, owner)
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_void_cas_pin_expires ON void_cas_pin(expires_at)")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_cas_usage (
            project_id TEXT PRIMARY KEY,
            blobs INTEGER NOT NULL DEFAULT 0,
            bytes INTEGER NOT NULL DEFAULT 0,
            staged_blobs INTEGER NOT NULL DEFAULT 0,
            staged_bytes INTEGER NOT NULL DEFAULT 0,
            deleted_blobs INTEGER NOT NULL DEFAULT 0,
            deleted_bytes INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_cas_gc_hour (
            project_id TEXT NOT NULL,
            bucket_hour TEXT NOT NULL,
            blobs INTEGER NOT NULL DEFAULT 0,
            bytes INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (project_id, bucket_hour)
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_cas_gc_state (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            continuation TEXT,
            updated_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    // Deploy idempotency receipts (`x-void-deploy-idempotency-key`): one row
    // per `(project_id, key)` naming the attempt the first request queued.
    // The farol trigger path owns the same table; `IF NOT EXISTS` keeps both
    // writers independent of boot ordering.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS deployment_idempotency ( \
             project_id TEXT NOT NULL, \
             idem_key TEXT NOT NULL, \
             deployment_id TEXT NOT NULL, \
             created_at TEXT NOT NULL, \
             PRIMARY KEY (project_id, idem_key) \
         )",
    )
    .execute(pool)
    .await?;
    // Operator API core: elevated sessions, the `/system/events` audit
    // shape, and operator-only suspension reasons.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_operator_session (
            id TEXT PRIMARY KEY NOT NULL,
            principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
            grant_id TEXT NOT NULL REFERENCES grant(id) ON DELETE CASCADE,
            expires_at TEXT NOT NULL,
            created_at TEXT NOT NULL,
            revoked_at TEXT
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_void_operator_session_grant ON void_operator_session(grant_id)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_operator_event (
            id TEXT PRIMARY KEY NOT NULL,
            actor_id TEXT NOT NULL,
            login TEXT NOT NULL,
            action TEXT NOT NULL,
            target TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('pending', 'success', 'failed')),
            http_status INTEGER,
            created_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_void_operator_event_created \
         ON void_operator_event(created_at DESC, id DESC)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_operator_user (
            principal_id TEXT PRIMARY KEY NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
            suspended_reason TEXT,
            updated_at TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    // Void platform email state (destination/domain/alias/operations,
    // 30-day idempotency and metadata logs, quota overrides). The complete
    // shape lives in `schema.sql`; the boot applies this idempotently.
    for sql in [
        "CREATE TABLE IF NOT EXISTS email_destination (
            id TEXT PRIMARY KEY NOT NULL,
            project_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
            address TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('pending', 'verified', 'failed')),
            verify_token_digest TEXT,
            verify_expires_at TEXT,
            created_at TEXT NOT NULL,
            verified_at TEXT,
            source TEXT NOT NULL DEFAULT 'user',
            UNIQUE (project_id, address)
        )",
        "CREATE INDEX IF NOT EXISTS idx_email_destination_project ON email_destination(project_id, created_at)",
        "CREATE TABLE IF NOT EXISTS email_project_settings (
            project_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
            alias TEXT NOT NULL UNIQUE,
            created_at TEXT NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS email_domain (
            domain TEXT PRIMARY KEY NOT NULL,
            project_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
            status TEXT NOT NULL CHECK (status IN ('pending', 'ready', 'disabled')),
            verify_token TEXT NOT NULL,
            ingress_secret TEXT NOT NULL,
            created_at TEXT NOT NULL,
            verified_at TEXT,
            updated_at TEXT NOT NULL
        )",
        "CREATE INDEX IF NOT EXISTS idx_email_domain_project ON email_domain(project_id, domain)",
        "CREATE TABLE IF NOT EXISTS email_operation (
            project_id TEXT NOT NULL,
            operation_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('pending', 'completed', 'failed', 'unknown')),
            readiness_json TEXT NOT NULL,
            error TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (project_id, operation_id)
        )",
        "CREATE TABLE IF NOT EXISTS email_idempotency (
            project_id TEXT NOT NULL,
            idem_key TEXT NOT NULL,
            digest TEXT NOT NULL,
            status INTEGER NOT NULL,
            body_json TEXT NOT NULL,
            operation_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            expires_at TEXT NOT NULL,
            PRIMARY KEY (project_id, idem_key)
        )",
        "CREATE INDEX IF NOT EXISTS idx_email_idempotency_expires ON email_idempotency(expires_at)",
        "CREATE TABLE IF NOT EXISTS email_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL,
            operation_id TEXT NOT NULL,
            timestamp TEXT NOT NULL,
            direction TEXT NOT NULL CHECK (direction IN ('sent', 'received')),
            recipient TEXT,
            status TEXT NOT NULL,
            error_code TEXT,
            provider_reference TEXT
        )",
        "CREATE INDEX IF NOT EXISTS idx_email_log_project_time ON email_log(project_id, timestamp DESC, id DESC)",
        // Instance-originated mail (`POST /api/v1/email/send`) counts in its
        // own bucket, never against a project's quota: one row per send,
        // never the subject or body.
        "CREATE TABLE IF NOT EXISTS instance_email_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            operation_id TEXT NOT NULL,
            timestamp TEXT NOT NULL,
            recipient TEXT NOT NULL,
            status TEXT NOT NULL,
            error_code TEXT
        )",
        "CREATE INDEX IF NOT EXISTS idx_instance_email_log_time ON instance_email_log(timestamp DESC, id DESC)",
        "CREATE TABLE IF NOT EXISTS email_limit (
            project_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
            monthly INTEGER,
            burst INTEGER,
            updated_at TEXT NOT NULL
        )",
    ] {
        sqlx::query(sql).execute(pool).await?;
    }
    // A 308-stamped database created before the per-deploy pin owner and
    // staged inventory columns still carries the old shapes: probe and heal
    // them here too, not only at boot.
    let mut conn = pool.acquire().await?;
    crate::migrate::heal_void_cas_gc_schema(&mut conn).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The original-sources retention table is created idempotently like the
    /// rest of the Void spike schema (fresh installs and request-path tests).
    #[tokio::test]
    async fn original_sources_table_is_created() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        apply_schema(&pool).await.expect("void schema");
        apply_schema(&pool)
            .await
            .expect("void schema is idempotent");
        let table: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'void_original_sources'",
        )
        .fetch_optional(&pool)
        .await
        .expect("table probe");
        assert_eq!(
            table.map(|(name,)| name),
            Some("void_original_sources".to_string())
        );
    }

    /// The void path owns `deployment_idempotency` too (the farol trigger
    /// path is not guaranteed to have run first), and the receipt goes
    /// through `drive_upload`'s own record path: a short bind would silently
    /// skip the `NOT NULL` row and every retry would redeploy.
    #[tokio::test]
    async fn idempotency_receipt_records() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        apply_schema(&pool).await.expect("void schema");
        apply_schema(&pool)
            .await
            .expect("void schema is idempotent");
        super::super::drive::record_idempotency(&pool, "app_1", "key-1", "dep_1").await;
        // A retry with the same key keeps the first receipt.
        super::super::drive::record_idempotency(&pool, "app_1", "key-1", "dep_2").await;
        let row: (String,) = sqlx::query_as(
            "SELECT deployment_id FROM deployment_idempotency WHERE project_id = ? AND idem_key = ?",
        )
        .bind("app_1")
        .bind("key-1")
        .fetch_one(&pool)
        .await
        .expect("receipt replays");
        assert_eq!(row.0, "dep_1");
    }

    /// Request-path schema application also heals a 308 pool still carrying
    /// the old 670a2b9b pin/usage shapes.
    #[tokio::test]
    async fn apply_schema_heals_old_308_cas_shapes() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(
            "CREATE TABLE void_cas_pin (
               object_key TEXT PRIMARY KEY NOT NULL,
               expires_at TEXT NOT NULL
             );
             CREATE TABLE void_cas_usage (
               project_id TEXT PRIMARY KEY NOT NULL,
               blobs INTEGER NOT NULL DEFAULT 0,
               bytes INTEGER NOT NULL DEFAULT 0,
               deleted_blobs INTEGER NOT NULL DEFAULT 0,
               deleted_bytes INTEGER NOT NULL DEFAULT 0,
               updated_at TEXT NOT NULL
             );",
        )
        .execute(&pool)
        .await
        .expect("old shape fixture");
        apply_schema(&pool).await.expect("heal on request path");
        let owner_pk: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('void_cas_pin') \
             WHERE name = 'owner' AND pk > 0",
        )
        .fetch_one(&pool)
        .await
        .expect("pin shape");
        assert_eq!(owner_pk, 1);
        let staged: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('void_cas_usage') \
             WHERE name IN ('staged_blobs', 'staged_bytes')",
        )
        .fetch_one(&pool)
        .await
        .expect("usage shape");
        assert_eq!(staged, 2);
    }
}
