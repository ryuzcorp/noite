//! Encrypted scoped-credential rows (SPEC, Scoped credentials).
//!
//! One row per tenant scope (`app:<app_id>`, `env:<env_id>`): the nonce and
//! AES-GCM ciphertext over JSON `{access_key, secret_key}`, plus the plaintext
//! the runner needs without decrypting (the store handle for revocation, the
//! prefix the key reaches, which store minted it, and whether the row is
//! still handed out). The KEK is a context-separated subkey of the instance
//! master key (`NOITE_MASTER_KEY` or the generated `master.key`), so the
//! bucket snapshot is not a key dump.

use sqlx::SqlitePool;

/// Serializes every mint and revoke with the app row delete: two callers
/// ensuring one scope at once (a fleet spawn racing a deploy) would otherwise
/// mint two keys for it, and a delete racing a mint would leave a `live` row
/// for a slug that is already free.
///
/// [`crate::db::delete_app`] takes it itself, so no caller can delete a row
/// unfenced: a mint either commits its row first (the delete marks it
/// `revoking` and the sweep retracts it) or starts after the row is gone and
/// refuses to mint. The orphan sweep relies on it too — an in-flight mint
/// holds the fence until its row commits, so waiting for it is what keeps a
/// half-minted key from reading as orphaned.
///
/// Per-process: the sweep assumes a single runner owns the DB (the
/// `owner.json` fence in SPEC, Runner state). Two runners sharing one SQLite
/// file would break the in-flight guarantee.
static MUTATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A cleanup marker is a lease, not a permanent lock. The owned network reap
/// is capped at 120 s and the marker is released in the same request; a
/// marker older than this belongs to a process that died mid-cleanup.
pub(crate) const TRANSFER_CLEANUP_LEASE_SECS: i64 = 600;

/// Hold the mint fence (see [`MUTATE`]): the guard is what proves the caller
/// may change a scope's credentials or delete the app that owns them.
pub(crate) async fn mutate_fence() -> tokio::sync::MutexGuard<'static, ()> {
    MUTATE.lock().await
}

/// A scoped key's lifecycle. `live` is handed to the tenant fleet; `revoking`
/// is no longer handed out and waits for the store delete (`sweep` retries it
/// on every pass). The row is deleted when the store accepts the delete, or
/// immediately when it was minted in a store this runner no longer
/// administers.
///
/// ```text
/// (none) --mint--> live --supersede/teardown--> revoking --store delete--> (gone)
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "lowercase")]
pub enum ScopedCredentialState {
    Live,
    Revoking,
}

impl ScopedCredentialState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Revoking => "revoking",
        }
    }
}

/// One `scoped_credential` row, as the two SELECTs below return it.
type ScopedRow = (
    String,
    String,
    String,
    String,
    String,
    ScopedCredentialState,
    Vec<u8>,
    Vec<u8>,
);

/// One `scoped_credential` row.
pub struct ScopedCredential {
    pub scope: String,
    pub app_id: String,
    pub handle: String,
    pub prefix: String,
    pub store: String,
    pub state: ScopedCredentialState,
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
}

/// A row to insert: all fields but the timestamp and state (always `live`).
pub struct NewScopedCredential<'a> {
    pub scope: &'a str,
    pub app_id: &'a str,
    pub handle: &'a str,
    pub prefix: &'a str,
    pub store: &'a str,
    pub nonce: &'a [u8],
    pub ciphertext: &'a [u8],
}

impl ScopedCredential {
    fn from_row(row: ScopedRow) -> Self {
        let (scope, app_id, handle, prefix, store, state, nonce, ciphertext) = row;
        Self {
            scope,
            app_id,
            handle,
            prefix,
            store,
            state,
            nonce,
            ciphertext,
        }
    }
}

/// The row the runner still hands out for `scope`, if any.
pub async fn live_scoped_credential(
    pool: &SqlitePool,
    scope: &str,
) -> sqlx::Result<Option<ScopedCredential>> {
    let row: Option<ScopedRow> = sqlx::query_as(
        "SELECT scope, app_id, handle, prefix, store, state, nonce, ciphertext \
             FROM main.scoped_credential WHERE scope = ? AND state = ?",
    )
    .bind(scope)
    .bind(ScopedCredentialState::Live)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(ScopedCredential::from_row))
}

/// The exact `scope` row, in either state. Transfer cleanup checks this
/// row's persisted identity before it reaps or revokes anything.
pub async fn scoped_credential(
    pool: &SqlitePool,
    scope: &str,
) -> sqlx::Result<Option<ScopedCredential>> {
    let row: Option<ScopedRow> = sqlx::query_as(
        "SELECT scope, app_id, handle, prefix, store, state, nonce, ciphertext \
             FROM main.scoped_credential WHERE scope = ?",
    )
    .bind(scope)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(ScopedCredential::from_row))
}

pub async fn insert_scoped_credential(
    pool: &SqlitePool,
    row: &NewScopedCredential<'_>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO main.scoped_credential \
         (scope, app_id, handle, prefix, store, state, nonce, ciphertext, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'live', ?, ?, datetime('now'))",
    )
    .bind(row.scope)
    .bind(row.app_id)
    .bind(row.handle)
    .bind(row.prefix)
    .bind(row.store)
    .bind(row.nonce)
    .bind(row.ciphertext)
    .execute(pool)
    .await?;
    Ok(())
}

/// Stop handing out the key `handle` names; [`super::mark`] sweeps retry the
/// store delete until it accepts.
pub async fn mark_scoped_credential_revoking(pool: &SqlitePool, handle: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE main.scoped_credential SET state = ?, updated_at = datetime('now') \
         WHERE handle = ? AND state = ?",
    )
    .bind(ScopedCredentialState::Revoking)
    .bind(handle)
    .bind(ScopedCredentialState::Live)
    .execute(pool)
    .await?;
    Ok(())
}

/// Every live key of one app and its environments: delete and rename (whose
/// prefixes moved) call it; the next spawn mints fresh keys.
pub async fn mark_app_scoped_credentials_revoking(
    pool: &SqlitePool,
    app_id: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE main.scoped_credential SET state = ?, updated_at = datetime('now') \
         WHERE app_id = ? AND state = ?",
    )
    .bind(ScopedCredentialState::Revoking)
    .bind(app_id)
    .bind(ScopedCredentialState::Live)
    .execute(pool)
    .await?;
    Ok(())
}

/// Refresh a live key's lease. Transfer scratch reuse runs this under the
/// mutation fence, so a sweep that re-checks staleness cannot revoke a key a
/// retry just adopted.
pub async fn touch_scoped_credential(pool: &SqlitePool, scope: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE main.scoped_credential SET updated_at = datetime('now') \
         WHERE scope = ? AND state = ?",
    )
    .bind(scope)
    .bind(ScopedCredentialState::Live)
    .execute(pool)
    .await?;
    Ok(())
}

/// Live one-operation transfer rows older than the lease. Cleanup uses the
/// rows' exact scope/prefix and only after the runner-side scratch paths are
/// confirmed empty; a row refreshed by a retry is no longer returned.
pub async fn stale_live_transfer_credentials(
    pool: &SqlitePool,
    older_than_secs: i64,
) -> sqlx::Result<Vec<ScopedCredential>> {
    let modifier = format!("-{older_than_secs} seconds");
    let rows: Vec<ScopedRow> = sqlx::query_as(
        "SELECT scope, app_id, handle, prefix, store, state, nonce, ciphertext \
         FROM main.scoped_credential WHERE state = ? AND scope LIKE 'transfer:%' \
         AND updated_at <= datetime('now', ?) ORDER BY updated_at",
    )
    .bind(ScopedCredentialState::Live)
    .bind(modifier)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(ScopedCredential::from_row).collect())
}

/// Atomically mark a transfer key revoking only if it is still live and its
/// lease has not been refreshed since the sweep observed it. `false` means a
/// retry adopted the row first; the sweep must keep the key.
pub async fn mark_transfer_revoking_if_stale(
    pool: &SqlitePool,
    scope: &str,
    older_than_secs: i64,
) -> sqlx::Result<bool> {
    let modifier = format!("-{older_than_secs} seconds");
    let result = sqlx::query(
        "UPDATE main.scoped_credential SET state = ?, updated_at = datetime('now') \
         WHERE scope = ? AND state = ? AND updated_at <= datetime('now', ?)",
    )
    .bind(ScopedCredentialState::Revoking)
    .bind(scope)
    .bind(ScopedCredentialState::Live)
    .bind(modifier)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Claim the single cleanup owner for one transfer scope. `true` means this
/// caller owns the bounded network reap; `false` means another sweep/request
/// already owns it or it was recently settled.
pub async fn claim_transfer_cleanup(pool: &SqlitePool, scope: &str) -> sqlx::Result<bool> {
    // A cleanup attempt is bounded (120 s network reap + release), so an
    // older marker belongs to a process that died. Take it over instead of
    // blocking the operation forever; a marker that is still fresh is owned.
    let cutoff = format!("-{TRANSFER_CLEANUP_LEASE_SECS} seconds");
    let result = sqlx::query(
        "INSERT INTO main.transfer_scratch_cleanup (scope, claimed_at) \
         VALUES (?, datetime('now')) \
         ON CONFLICT(scope) DO UPDATE SET claimed_at = datetime('now') \
         WHERE transfer_scratch_cleanup.claimed_at < datetime('now', ?)",
    )
    .bind(scope)
    .bind(&cutoff)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Drop markers whose owner can no longer be running. Called from the
/// mutation-fenced part of the credential sweep so crashed cleanups do not
/// accumulate rows.
pub async fn reap_stale_transfer_cleanups(pool: &SqlitePool) -> sqlx::Result<u64> {
    let cutoff = format!("-{TRANSFER_CLEANUP_LEASE_SECS} seconds");
    let result = sqlx::query(
        "DELETE FROM main.transfer_scratch_cleanup WHERE claimed_at < datetime('now', ?)",
    )
    .bind(&cutoff)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Release the cleanup owner, whether the attempt succeeded or must retry.
pub async fn release_transfer_cleanup(pool: &SqlitePool, scope: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM main.transfer_scratch_cleanup WHERE scope = ?")
        .bind(scope)
        .execute(pool)
        .await?;
    Ok(())
}

/// Whether a cleanup owner currently exists for `scope`. Reuse refuses while
/// this is true so a retry cannot race an operator reap of the same prefix.
pub async fn transfer_cleanup_claimed(pool: &SqlitePool, scope: &str) -> sqlx::Result<bool> {
    let cutoff = format!("-{TRANSFER_CLEANUP_LEASE_SECS} seconds");
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM main.transfer_scratch_cleanup \
         WHERE scope = ? AND claimed_at >= datetime('now', ?) LIMIT 1",
    )
    .bind(scope)
    .bind(&cutoff)
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

/// Every key still awaiting its store delete.
pub async fn revoking_scoped_credentials(pool: &SqlitePool) -> sqlx::Result<Vec<ScopedCredential>> {
    let rows: Vec<ScopedRow> = sqlx::query_as(
        "SELECT scope, app_id, handle, prefix, store, state, nonce, ciphertext \
             FROM main.scoped_credential WHERE state = ? ORDER BY updated_at",
    )
    .bind(ScopedCredentialState::Revoking)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(ScopedCredential::from_row).collect())
}

pub async fn delete_scoped_credential(pool: &SqlitePool, handle: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM main.scoped_credential WHERE handle = ?")
        .bind(handle)
        .execute(pool)
        .await?;
    Ok(())
}

/// Every key row reaching `prefix`, `live` or `revoking`, whatever app it was
/// minted for. [`crate::credentials::ensure`] reads it before it mints:
/// a key whose app row is gone is a previous owner of the prefix (a delete
/// that never reached its revoke) and must be revoked before a new owner gets
/// the same objects.
pub async fn scoped_credentials_for_prefix(
    pool: &SqlitePool,
    prefix: &str,
) -> sqlx::Result<Vec<ScopedCredential>> {
    let rows: Vec<ScopedRow> = sqlx::query_as(
        "SELECT scope, app_id, handle, prefix, store, state, nonce, ciphertext \
         FROM main.scoped_credential WHERE prefix = ? ORDER BY updated_at",
    )
    .bind(prefix)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(ScopedCredential::from_row).collect())
}

/// Every key row whose owner is gone: its app row, or — for an `env:<id>`
/// scope — its environment row (a teardown that could not mark or drop the
/// row). The row may be `live` when a delete was interrupted before the atomic
/// mark, or `revoking` when the store delete never landed.
pub async fn orphan_scoped_credentials(pool: &SqlitePool) -> sqlx::Result<Vec<ScopedCredential>> {
    let rows: Vec<ScopedRow> = sqlx::query_as(
        "SELECT scope, app_id, handle, prefix, store, state, nonce, ciphertext \
         FROM main.scoped_credential \
         WHERE app_id <> 'platform' \
           AND (app_id NOT IN (SELECT id FROM main.app) \
            OR (scope LIKE 'env:%' \
                AND substr(scope, 5) NOT IN (SELECT id FROM main.environment))) \
         ORDER BY updated_at",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(ScopedCredential::from_row).collect())
}

/// The scopes of operator-token rows whose owner is gone (the app row, or the
/// `env:<id>` environment row). The reserved control fleet's row
/// (`app_id = '_control'`) never has an app row and is kept.
pub async fn orphan_operator_token_scopes(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT scope FROM main.fleet_operator_token \
         WHERE app_id <> '_control' \
           AND app_id <> 'platform' \
           AND (app_id NOT IN (SELECT id FROM main.app) \
                OR (scope LIKE 'env:%' \
                    AND substr(scope, 5) NOT IN (SELECT id FROM main.environment)))",
    )
    .fetch_all(pool)
    .await
}

/// Every `scoped_credential` handle, live or revoking: the orphan sweep
/// keeps any listed principal one of these names.
pub async fn all_scoped_credential_handles(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT handle FROM main.scoped_credential")
        .fetch_all(pool)
        .await
}

/// Whether any `scoped_credential` row names `handle`: the orphan sweep's
/// per-key re-check under the mint fence (see `crate::credentials::orphan_sweep`).
pub async fn scoped_credential_handle_exists(
    pool: &SqlitePool,
    handle: &str,
) -> sqlx::Result<bool> {
    let found: Option<String> =
        sqlx::query_scalar("SELECT handle FROM main.scoped_credential WHERE handle = ? LIMIT 1")
            .bind(handle)
            .fetch_optional(pool)
            .await?;
    Ok(found.is_some())
}

/// The stored token row for `scope` (`app:<id>`, `env:<id>`, `control`),
/// as nonce + ciphertext over the token, if any. Sealed under a
/// context-separated subkey of the instance master key (see
/// `crate::credentials::credentials`), so the bucket snapshot is not a token dump.
pub async fn get_operator_token(
    pool: &SqlitePool,
    scope: &str,
) -> sqlx::Result<Option<(Vec<u8>, Vec<u8>)>> {
    sqlx::query_as("SELECT nonce, ciphertext FROM main.fleet_operator_token WHERE scope = ?")
        .bind(scope)
        .fetch_optional(pool)
        .await
}

/// Store a freshly minted token row. The caller holds the mint fence, so a
/// primary-key conflict means a second runner owns this database (the
/// `owner.json` fence forbids that) — it surfaces as an error, never a
/// silent overwrite.
pub async fn insert_operator_token(
    pool: &SqlitePool,
    scope: &str,
    app_id: &str,
    nonce: &[u8],
    ciphertext: &[u8],
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO main.fleet_operator_token (scope, app_id, nonce, ciphertext, updated_at) \
         VALUES (?, ?, ?, ?, datetime('now'))",
    )
    .bind(scope)
    .bind(app_id)
    .bind(nonce)
    .bind(ciphertext)
    .execute(pool)
    .await?;
    Ok(())
}

/// Drop one fleet's token row. The caller (`crate::credentials::credentials`) must also
/// evict the process cache, or a live caller keeps presenting a dead token.
pub async fn remove_operator_token_row(pool: &SqlitePool, scope: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM main.fleet_operator_token WHERE scope = ?")
        .bind(scope)
        .execute(pool)
        .await?;
    Ok(())
}

/// Drop every token row of one app and its environments (app delete).
pub async fn remove_app_operator_token_rows(pool: &SqlitePool, app_id: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM main.fleet_operator_token WHERE app_id = ?")
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The scopes whose token rows belong to `app_id`: the cache keys the app
/// delete has to evict alongside the rows.
pub async fn operator_token_scopes_for_app(
    pool: &SqlitePool,
    app_id: &str,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT scope FROM main.fleet_operator_token WHERE app_id = ?")
        .bind(app_id)
        .fetch_all(pool)
        .await
}

/// Every still-handed-out scoped row. The explicit reissue path
/// (`crate::credentials::reissue_undecryptable`) opens each one under the
/// instance master key and marks whatever no longer opens `revoking`.
// REMAINDER (Authority): consumed only by the reissue path above until the
// operator command lands (see `crate::credentials::ReissueReport`).
pub async fn live_scoped_credentials(pool: &SqlitePool) -> sqlx::Result<Vec<ScopedCredential>> {
    sqlx::query_as(
        "SELECT scope, app_id, handle, prefix, store, state, nonce, ciphertext \
         FROM main.scoped_credential WHERE state = 'live'",
    )
    .fetch_all(pool)
    .await
    .map(|rows: Vec<ScopedRow>| rows.into_iter().map(ScopedCredential::from_row).collect())
}

/// Every operator-token row with its ciphertext. Same reissue consumer as
/// [`live_scoped_credentials`]: rows that no longer open are dropped (the
/// process cache eviction is the caller's job).
// REMAINDER (Authority): see [`live_scoped_credentials`].
pub async fn all_operator_tokens(
    pool: &SqlitePool,
) -> sqlx::Result<Vec<(String, String, Vec<u8>, Vec<u8>)>> {
    sqlx::query_as("SELECT scope, app_id, nonce, ciphertext FROM main.fleet_operator_token")
        .fetch_all(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect;

    fn new_row<'a>(scope: &'a str, app_id: &'a str, handle: &'a str) -> NewScopedCredential<'a> {
        NewScopedCredential {
            scope,
            app_id,
            handle,
            prefix: "fleets/a/",
            store: "minio|http://rustfs:9000|noite",
            nonce: b"nonce-12-bytes",
            ciphertext: b"ciphertext",
        }
    }
    #[tokio::test]
    async fn lifecycle_marks_then_deletes() {
        let pool = connect("sqlite::memory:").await.expect("memory db");
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS main.scoped_credential (scope TEXT PRIMARY KEY NOT NULL, \
             app_id TEXT NOT NULL, handle TEXT NOT NULL, prefix TEXT NOT NULL, \
             store TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'live', nonce BLOB NOT NULL, \
             ciphertext BLOB NOT NULL, updated_at TEXT NOT NULL)",
        )
        .execute(&pool)
        .await
        .expect("test table");
        insert_scoped_credential(&pool, &new_row("app:a", "a", "h1"))
            .await
            .expect("insert");
        assert!(live_scoped_credential(&pool, "app:a")
            .await
            .expect("read")
            .is_some());
        mark_app_scoped_credentials_revoking(&pool, "a")
            .await
            .expect("mark");
        assert!(live_scoped_credential(&pool, "app:a")
            .await
            .expect("read")
            .is_none());
        assert_eq!(
            revoking_scoped_credentials(&pool)
                .await
                .expect("pending")
                .len(),
            1
        );
        delete_scoped_credential(&pool, "h1").await.expect("delete");
        assert!(revoking_scoped_credentials(&pool)
            .await
            .expect("pending")
            .is_empty());
        pool.close().await;
    }
}
