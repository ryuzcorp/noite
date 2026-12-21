//! The Void platform tables live in `schema.void.sql`, executed once at boot
//! via `db::ensure_boot_schema` (plus the 308-shape heal in code below).
//! The complete shape also lives in `schema.sql` (applied at boot by
//! `db::connect`). Nothing here ALTERs: 0.3 is unreleased, so tables take
//! their final shape on a fresh install.

#[cfg(test)]
mod tests {
    /// The original-sources retention table is created idempotently like the
    /// rest of the Void spike schema (fresh installs and schema unit tests).
    #[tokio::test]
    async fn original_sources_table_is_created() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        crate::db::ensure_boot_schema(&pool)
            .await
            .expect("boot schema");
        crate::db::ensure_boot_schema(&pool)
            .await
            .expect("boot schema is idempotent");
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
        crate::db::ensure_boot_schema(&pool)
            .await
            .expect("boot schema");
        crate::db::ensure_boot_schema(&pool)
            .await
            .expect("boot schema is idempotent");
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
        crate::db::ensure_boot_schema(&pool)
            .await
            .expect("boot schema heals the old shape");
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
