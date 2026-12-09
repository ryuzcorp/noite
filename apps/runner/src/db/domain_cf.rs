//! Cloudflare-for-SaaS linkage rows (`domain_cf`): the CF custom hostname
//! id behind each claim registered on the instance's zone, plus the last
//! CF status seen. The `app_domain` row stays the source of truth for
//! routing; this table only tracks the CF object so removal and the
//! rival-winner cleanup can delete it.

use sqlx::SqlitePool;

use crate::models::now_iso;

/// One tracked CF object.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DomainCf {
    pub hostname: String,
    pub app_id: String,
    pub cf_id: String,
    pub cf_status: String,
    pub updated_at: String,
}

/// Record (or refresh) the CF object behind a claim.
pub async fn upsert_cf(
    pool: &SqlitePool,
    hostname: &str,
    app_id: &str,
    cf_id: &str,
    cf_status: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO domain_cf (hostname, app_id, cf_id, cf_status, updated_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT (hostname, app_id) DO UPDATE SET cf_id = excluded.cf_id, \
         cf_status = excluded.cf_status, updated_at = excluded.updated_at",
    )
    .bind(hostname)
    .bind(app_id)
    .bind(cf_id)
    .bind(cf_status)
    .bind(now_iso())
    .execute(pool)
    .await
    .map(|_| ())
}

/// The tracked CF object behind one claim, if the claim was registered.
pub async fn get_cf(
    pool: &SqlitePool,
    hostname: &str,
    app_id: &str,
) -> sqlx::Result<Option<DomainCf>> {
    sqlx::query_as::<_, DomainCf>("SELECT * FROM domain_cf WHERE hostname = ? AND app_id = ?")
        .bind(hostname)
        .bind(app_id)
        .fetch_optional(pool)
        .await
}

/// Refresh the last CF status seen (the verify poll).
pub async fn set_cf_status(
    pool: &SqlitePool,
    hostname: &str,
    app_id: &str,
    cf_status: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE domain_cf SET cf_status = ?, updated_at = ? WHERE hostname = ? AND app_id = ?",
    )
    .bind(cf_status)
    .bind(now_iso())
    .bind(hostname)
    .bind(app_id)
    .execute(pool)
    .await
    .map(|_| ())
}

/// Drop the tracking row; returns the CF id the caller should delete, if any.
pub async fn take_cf(
    pool: &SqlitePool,
    hostname: &str,
    app_id: &str,
) -> sqlx::Result<Option<String>> {
    let row = get_cf(pool, hostname, app_id).await?;
    if row.is_some() {
        sqlx::query("DELETE FROM domain_cf WHERE hostname = ? AND app_id = ?")
            .bind(hostname)
            .bind(app_id)
            .execute(pool)
            .await?;
    }
    Ok(row.map(|r| r.cf_id))
}

/// Tracking rows for rival claims on one hostname, excluding the winner:
/// the rival-winner cleanup deletes their CF objects too.
pub async fn rivals_cf(
    pool: &SqlitePool,
    hostname: &str,
    winner_app_id: &str,
) -> sqlx::Result<Vec<DomainCf>> {
    sqlx::query_as::<_, DomainCf>("SELECT * FROM domain_cf WHERE hostname = ? AND app_id != ?")
        .bind(hostname)
        .bind(winner_app_id)
        .fetch_all(pool)
        .await
}

/// Drop every tracking row of one app (the app delete path).
pub async fn delete_cf_for_app(pool: &SqlitePool, app_id: &str) -> sqlx::Result<u64> {
    sqlx::query("DELETE FROM domain_cf WHERE app_id = ?")
        .bind(app_id)
        .execute(pool)
        .await
        .map(|done| done.rows_affected())
}

/// Every tracked CF object of one app (the app delete path deletes each at
/// Cloudflare, best-effort, before dropping the rows).
pub async fn list_cf_for_app(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Vec<DomainCf>> {
    sqlx::query_as::<_, DomainCf>("SELECT * FROM domain_cf WHERE app_id = ?")
        .bind(app_id)
        .fetch_all(pool)
        .await
}
