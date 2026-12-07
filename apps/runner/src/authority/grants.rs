//! Grant mint/revoke/list: the only writers of `grant` rows.
//!
//! Minting generates an opaque bearer, stores only its SHA-256 digest, and
//! hands the bearer to the caller exactly once. Revocation is a synchronous
//! single-statement update, so [`super::authenticate`] observes it on the
//! very next request. Neither function audits: the caller (the admin
//! channel or the approval redemption) owns the actor context and writes
//! the audit row alongside.

use sqlx::SqlitePool;

use super::{bearer_digest, mint_bearer, parse_scopes, scopes_json, Resource, Scope};
use crate::models::{new_id, now_iso};

/// What [`create_grant`] mints. The typed [`Resource`] makes an
/// under-scoped row unrepresentable: a target grant always names both ids.
pub struct NewGrant {
    pub principal_id: String,
    pub label: String,
    pub scopes: Vec<Scope>,
    pub resource: Resource,
    pub expires_at: Option<String>,
}

/// A `grant` row without its digest: digests never leave the database.
pub struct GrantMeta {
    pub id: String,
    pub principal_id: String,
    pub label: String,
    pub scopes: Vec<Scope>,
    pub resource: Resource,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
    pub created_at: String,
}

type GrantRow = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);

fn meta_from_row(row: GrantRow) -> Option<GrantMeta> {
    let (
        id,
        principal_id,
        label,
        scopes_json,
        resource_type,
        project_id,
        target_id,
        expires_at,
        revoked_at,
        created_at,
    ) = row;
    let resource = Resource::read(&resource_type, project_id, target_id)?;
    Some(GrantMeta {
        id,
        principal_id,
        label,
        scopes: parse_scopes(&scopes_json),
        resource,
        expires_at,
        revoked_at,
        created_at,
    })
}

/// Mint a grant: one atomic INSERT. Returns the row meta plus the bearer —
/// the only moment the bearer exists outside the caller's hands. Takes any
/// executor so callers can mint inside their own `BEGIN IMMEDIATE`
/// transaction (with the audit row) instead of autocommit.
pub async fn create_grant<'e, E>(
    executor: E,
    grant: &NewGrant,
) -> Result<(GrantMeta, String), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let bearer = mint_bearer();
    let digest = bearer_digest(&bearer);
    let id = new_id();
    let now = now_iso();
    let (resource_type, project_id, target_id) = grant.resource.parts();
    sqlx::query(
        "INSERT INTO grant (id, principal_id, label, token_digest, scopes, resource_type, \
         project_id, target_id, expires_at, revoked_at, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?)",
    )
    .bind(&id)
    .bind(&grant.principal_id)
    .bind(&grant.label)
    .bind(&digest)
    .bind(scopes_json(&grant.scopes))
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(&grant.expires_at)
    .bind(&now)
    .execute(executor)
    .await?;
    Ok((
        GrantMeta {
            id,
            principal_id: grant.principal_id.clone(),
            label: grant.label.clone(),
            scopes: grant.scopes.clone(),
            resource: grant.resource.clone(),
            expires_at: grant.expires_at.clone(),
            revoked_at: None,
            created_at: now,
        },
        bearer,
    ))
}

/// One grant row by id, without its digest. The Void token handlers load
/// the target before revoking or renewing so a credential id can never
/// address another principal's grant or another project's token.
pub async fn get_grant(pool: &SqlitePool, id: &str) -> Result<Option<GrantMeta>, sqlx::Error> {
    let row: Option<GrantRow> = sqlx::query_as(
        "SELECT id, principal_id, label, scopes, resource_type, project_id, target_id, \
         expires_at, revoked_at, created_at FROM grant WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(meta_from_row))
}

/// Revoke a grant: one atomic UPDATE. Returns whether a live grant was
/// revoked (unknown and already-revoked ids both read as `false`).
pub async fn revoke_grant<'e, E>(executor: E, id: &str) -> Result<bool, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let done = sqlx::query("UPDATE grant SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
        .bind(now_iso())
        .bind(id)
        .execute(executor)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Every grant of one principal (or all grants), newest first, without
/// digests. The admin channel's `grant list`.
pub async fn list_grants(
    pool: &SqlitePool,
    principal_id: Option<&str>,
) -> Result<Vec<GrantMeta>, sqlx::Error> {
    let rows: Vec<GrantRow> =
        match principal_id {
            Some(principal) => sqlx::query_as(
                "SELECT id, principal_id, label, scopes, resource_type, project_id, target_id, \
                 expires_at, revoked_at, created_at FROM grant WHERE principal_id = ? ORDER BY created_at DESC",
            )
            .bind(principal)
            .fetch_all(pool)
            .await?,
            None => sqlx::query_as(
                "SELECT id, principal_id, label, scopes, resource_type, project_id, target_id, \
                 expires_at, revoked_at, created_at FROM grant ORDER BY created_at DESC",
            )
            .fetch_all(pool)
            .await?,
        };
    Ok(rows.into_iter().filter_map(meta_from_row).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::authority::{authenticate, create_principal};
    use crate::db::connect;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority-grants");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    #[tokio::test]
    async fn minted_bearer_authenticates_but_digest_is_not_the_bearer() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("seed principal");
        let (meta, bearer) = create_grant(
            &pool,
            &NewGrant {
                principal_id: "p1".to_string(),
                label: "ci".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint");
        let access = authenticate(&pool, &bearer)
            .await
            .expect("db")
            .expect("grant");
        assert_eq!(access.grant_id, meta.id);
        // The stored row holds only the digest: the bearer appears nowhere.
        let digest: String = sqlx::query_scalar("SELECT token_digest FROM grant WHERE id = ?")
            .bind(&meta.id)
            .fetch_one(&pool)
            .await
            .expect("row");
        assert_ne!(digest, bearer);
        assert!(!digest.contains(&bearer));
        assert_eq!(digest, bearer_digest(&bearer));
    }

    #[tokio::test]
    async fn revoke_is_idempotent_and_immediate() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("seed principal");
        let (meta, bearer) = create_grant(
            &pool,
            &NewGrant {
                principal_id: "p1".to_string(),
                label: String::new(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint");
        assert!(revoke_grant(&pool, &meta.id).await.expect("db"));
        assert!(!revoke_grant(&pool, &meta.id).await.expect("db"));
        assert!(!revoke_grant(&pool, "missing").await.expect("db"));
        assert!(authenticate(&pool, &bearer).await.expect("db").is_none());
    }

    #[tokio::test]
    async fn list_hides_digests_but_shows_everything_else() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("seed principal");
        let (meta, _) = create_grant(
            &pool,
            &NewGrant {
                principal_id: "p1".to_string(),
                label: "one".to_string(),
                scopes: vec![Scope::ProjectDeploy],
                resource: Resource::Project {
                    project_id: "proj-a".to_string(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("mint");
        let listed = list_grants(&pool, Some("p1")).await.expect("db");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, meta.id);
        assert_eq!(listed[0].scopes, vec![Scope::ProjectDeploy]);
        assert!(list_grants(&pool, Some("nobody"))
            .await
            .expect("db")
            .is_empty());
    }
}
