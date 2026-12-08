//! Stored passkey credentials (SPEC-V2 §4.4).
//!
//! One row per enrolled passkey in `passkey_credential`, keyed by its
//! credential id (base64url, globally unique across principals — the
//! PRIMARY KEY enforces it). The public key stays in COSE bytes with its
//! algorithm label; the sign counter is the last verified value. No secrets
//! land here: digests of session and token bearers live in their own
//! tables. Every writer takes the caller's transaction so enrollment and
//! login commit their credential row, ceremony consumption, and audit row
//! together.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use sqlx::SqlitePool;

use super::webauthn::StoredKey;
use crate::models::now_iso;

/// One enrolled passkey as the list endpoint serves it: metadata only, never
/// key material. The full COSE key travels only through [`credential_for_auth`].
/// `sign_count` is the last verified counter (counterless authenticators stay 0).
#[derive(Debug, Clone)]
pub struct Passkey {
    pub id: String,
    pub alg: i32,
    pub sign_count: i64,
    pub transports: String,
    pub aaguid: String,
    pub label: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

/// What the login path needs: the key, its owner for attribution, and the
/// owner's standing for the early refused-audit. The counter and the standing
/// are re-read inside the redeem transaction (a concurrent login or disable
/// between lookup and claim must not slip through).
pub struct CredentialAuth {
    pub principal_id: String,
    pub principal_disabled: bool,
    pub key: StoredKey,
}

/// Why registration refused to store.
#[derive(Debug, thiserror::Error)]
pub enum RegisterError {
    /// The credential id is already enrolled — on any principal. Credential
    /// ids are globally unique by PRIMARY KEY, so this is a duplicate
    /// enrollment, never a merge.
    #[error("credential is already enrolled")]
    CredentialExists,
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

type PasskeyRow = (
    String,
    i64,
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
);

fn passkey_from_row(row: PasskeyRow) -> Passkey {
    Passkey {
        id: row.0,
        alg: row.1 as i32,
        sign_count: row.2,
        transports: row.3,
        aaguid: row.4,
        label: row.5,
        created_at: row.6,
        last_used_at: row.7,
    }
}

/// The credential id the browser reports, in the database's encoding.
pub fn encode_cred_id(raw: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(raw)
}

/// Store a verified registration. The caller verified the ceremony first
/// (see `authority::webauthn`); this is the durable half. Takes any
/// executor so enrollment commits inside the caller's `BEGIN IMMEDIATE`
/// transaction.
///
/// What to store travels as one [`NewCredential`]: nine loose arguments
/// read worse at both call sites and trip clippy's argument count.
#[derive(Debug, Clone)]
pub struct NewCredential {
    pub principal_id: String,
    pub cred_id: String,
    pub alg: i32,
    pub cose_key: Vec<u8>,
    pub sign_count: u32,
    pub transports: String,
    pub aaguid_hex: String,
    pub label: String,
}

/// Remember the `user.id` the options call sent for this credential, so a
/// discoverable login can bind the echoed handle to the registration
/// ceremony that created it. Runs in the caller's transaction next to the
/// credential insert. Credentials enrolled before this table existed have
/// no row, and the login check lets those legacy rows through.
pub async fn record_user_handle<'e, E>(
    executor: E,
    cred_id: &str,
    user_handle: &[u8],
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query("INSERT INTO passkey_user_handle (cred_id, user_handle) VALUES (?, ?)")
        .bind(cred_id)
        .bind(user_handle)
        .execute(executor)
        .await?;
    Ok(())
}

pub async fn register_credential<'e, E>(
    executor: E,
    credential: &NewCredential,
) -> Result<(), RegisterError>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let now = now_iso();
    let result = sqlx::query(
        "INSERT INTO passkey_credential \
         (cred_id, principal_id, alg, cose_key, sign_count, transports, aaguid, label, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&credential.cred_id)
    .bind(&credential.principal_id)
    .bind(credential.alg as i64)
    .bind(&credential.cose_key)
    .bind(credential.sign_count as i64)
    .bind(&credential.transports)
    .bind(&credential.aaguid_hex)
    .bind(&credential.label)
    .bind(&now)
    .execute(executor)
    .await;
    match result {
        Ok(_) => Ok(()),
        Err(e) => {
            if let sqlx::Error::Database(db) = &e {
                if db.is_unique_violation() {
                    return Err(RegisterError::CredentialExists);
                }
            }
            Err(RegisterError::Db(e))
        }
    }
}

/// Load a credential for assertion verification, with its owner's standing.
pub async fn credential_for_auth(
    pool: &SqlitePool,
    cred_id: &str,
) -> Result<Option<CredentialAuth>, sqlx::Error> {
    let row: Option<(String, i64, Vec<u8>, Option<String>)> = sqlx::query_as(
        "SELECT c.principal_id, c.alg, c.cose_key, p.disabled_at \
         FROM passkey_credential c JOIN principal p ON p.id = c.principal_id \
         WHERE c.cred_id = ?",
    )
    .bind(cred_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(principal_id, alg, cose_key, disabled_at)| CredentialAuth {
            principal_id,
            principal_disabled: disabled_at.is_some(),
            key: StoredKey {
                alg: alg as i32,
                cose_key,
            },
        },
    ))
}

/// Record a verified assertion: new counter plus last-use stamp.
pub async fn record_assertion<'e, E>(
    executor: E,
    cred_id: &str,
    sign_count: u32,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query("UPDATE passkey_credential SET sign_count = ?, last_used_at = ? WHERE cred_id = ?")
        .bind(sign_count as i64)
        .bind(now_iso())
        .bind(cred_id)
        .execute(executor)
        .await?;
    Ok(())
}

/// Every credential of one principal, newest last (enrollment order).
pub async fn list_credentials<'e, E>(
    executor: E,
    principal_id: &str,
) -> Result<Vec<Passkey>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let rows: Vec<PasskeyRow> = sqlx::query_as(
        "SELECT cred_id, alg, sign_count, transports, aaguid, label, created_at, last_used_at \
         FROM passkey_credential WHERE principal_id = ? ORDER BY created_at ASC, rowid ASC",
    )
    .bind(principal_id)
    .fetch_all(executor)
    .await?;
    Ok(rows.into_iter().map(passkey_from_row).collect())
}

/// Remove one credential of one principal. A credential id never addresses
/// another principal's row. Returns whether a live row was removed.
pub async fn remove_credential<'e, E>(
    executor: E,
    principal_id: &str,
    cred_id: &str,
) -> Result<bool, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let done = sqlx::query("DELETE FROM passkey_credential WHERE cred_id = ? AND principal_id = ?")
        .bind(cred_id)
        .bind(principal_id)
        .execute(executor)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Remove every credential of one principal (break-glass recovery).
/// Returns the removed count.
pub async fn remove_all_credentials<'e, E>(
    executor: E,
    principal_id: &str,
) -> Result<u64, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let done = sqlx::query("DELETE FROM passkey_credential WHERE principal_id = ?")
        .bind(principal_id)
        .execute(executor)
        .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::create_principal;
    use crate::db::connect;
    use crate::models::{new_id, now_iso};

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority-passkey");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    async fn principal(pool: &SqlitePool) -> String {
        let id = new_id();
        create_principal(pool, &id, "operator", "op")
            .await
            .expect("principal");
        id
    }

    #[test]
    fn cred_id_encoding_is_base64url() {
        assert_eq!(encode_cred_id(&[0xfb, 0xff, 0xfe]), "-__-");
    }

    #[tokio::test]
    async fn duplicate_cred_id_refused_across_principals() {
        let (pool, _guard) = pool().await;
        let a = principal(&pool).await;
        let b = principal(&pool).await;
        let first = NewCredential {
            principal_id: a.clone(),
            cred_id: "cred-1".to_string(),
            alg: -7,
            cose_key: vec![1, 2],
            sign_count: 0,
            transports: "[]".to_string(),
            aaguid_hex: String::new(),
            label: "k".to_string(),
        };
        register_credential(&pool, &first).await.expect("first");
        let duplicate = NewCredential {
            principal_id: b,
            ..first
        };
        let err = register_credential(&pool, &duplicate)
            .await
            .expect_err("duplicate");
        assert!(matches!(err, RegisterError::CredentialExists));
    }

    #[tokio::test]
    async fn remove_is_principal_scoped() {
        let (pool, _guard) = pool().await;
        let a = principal(&pool).await;
        let b = principal(&pool).await;
        register_credential(
            &pool,
            &NewCredential {
                principal_id: a.clone(),
                cred_id: "cred-1".to_string(),
                alg: -7,
                cose_key: vec![1, 2],
                sign_count: 3,
                transports: "[]".to_string(),
                aaguid_hex: String::new(),
                label: "k".to_string(),
            },
        )
        .await
        .expect("register");
        assert!(!remove_credential(&pool, &b, "cred-1")
            .await
            .expect("remove"));
        let auth = credential_for_auth(&pool, "cred-1").await.expect("load");
        assert!(auth.is_some());
        assert!(remove_credential(&pool, &a, "cred-1")
            .await
            .expect("remove"));
        assert!(credential_for_auth(&pool, "cred-1")
            .await
            .expect("load")
            .is_none());
        let _ = now_iso();
    }
}
