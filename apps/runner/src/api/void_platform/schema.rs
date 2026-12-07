//! Module-owned tables. All `CREATE TABLE IF NOT EXISTS`, additive to the
//! runner schema; nothing here touches app, deploy, or target tables.

use sqlx::SqlitePool;

/// Idempotent schema for the Void spike. Safe to run per request next to
/// the guarded writers.
/// `duplicate column name` is the expected already-migrated path for the
/// additive `ALTER`s below; anything else is worth noise but not a failure.
fn warn_unless_duplicate(e: sqlx::Error, column: &str) {
    let msg = e.to_string();
    if !msg.contains("duplicate column") {
        tracing::warn!(%e, column, "void login migration failed");
    }
}

/// Idempotent schema for the Void spike. Safe to run per request next to
/// the guarded writers.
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
    // Additive hardening columns for installs created before them. Each
    // `ALTER` runs once and is a no-op afterwards; the statements are
    // inline literals so the SQL lint stays happy.
    if let Err(e) =
        sqlx::query("ALTER TABLE void_login ADD COLUMN expires_at TEXT NOT NULL DEFAULT ''")
            .execute(pool)
            .await
    {
        warn_unless_duplicate(e, "expires_at");
    }
    if let Err(e) = sqlx::query("ALTER TABLE void_login ADD COLUMN parent_grant_id TEXT")
        .execute(pool)
        .await
    {
        warn_unless_duplicate(e, "parent_grant_id");
    }
    if let Err(e) = sqlx::query("ALTER TABLE void_login ADD COLUMN grant_expires_at TEXT")
        .execute(pool)
        .await
    {
        warn_unless_duplicate(e, "grant_expires_at");
    }
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS void_upload (
            token_digest TEXT PRIMARY KEY,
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The void path owns `deployment_idempotency` too (the farol trigger
    /// path is not guaranteed to have run first), and every placeholder
    /// binds: a short bind silently skips the `NOT NULL` row and every
    /// retry redeploys.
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
        sqlx::query(
            "INSERT OR IGNORE INTO deployment_idempotency (project_id, idem_key, deployment_id, created_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind("app_1")
        .bind("key-1")
        .bind("dep_1")
        .bind("2026-12-07T00:00:00.000Z")
        .execute(&pool)
        .await
        .expect("receipt insert");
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
}
