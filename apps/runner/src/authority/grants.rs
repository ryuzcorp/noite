//! Grant mint/revoke/list: the only writers of `grant` rows.
//!
//! Minting generates an opaque bearer, stores only its SHA-256 digest, and
//! hands the bearer to the caller exactly once. Revocation is a synchronous
//! single-statement update, so [`super::authenticate`] observes it on the
//! very next request. Neither function audits: the caller (the admin
//! channel or the approval redemption) owns the actor context and writes
//! the audit row alongside.

use sqlx::{SqliteConnection, SqlitePool};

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

/// What one admin-channel revoke resolved to. The operator names a grant by
/// its id or a leading prefix (the list shows full ids; humans shorten
/// them): an exact hit wins even when it prefixes others, a unique prefix
/// resolves, and several hits refuse instead of guessing. Trimming is the
/// resolver's job, so a pasted id with surrounding whitespace revokes
/// instead of reporting unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevokeResolution {
    /// A live grant was revoked; carries its full id.
    Revoked(String),
    /// The id names a grant that already carries `revoked_at`.
    AlreadyRevoked(String),
    /// No grant id equals or starts with the trimmed input.
    Unknown,
    /// Several grant ids share the prefix; carries up to 10 full ids.
    Ambiguous(Vec<String>),
}

/// Revoke by id or unique prefix: the admin channel's resolver. Exact
/// matching (and the `false`-on-missing contract) stays on
/// [`revoke_grant`], which the token handlers keep using — a credential
/// id there must never prefix-resolve to another grant.
pub async fn revoke_grant_match(
    conn: &mut SqliteConnection,
    raw_id: &str,
) -> Result<RevokeResolution, sqlx::Error> {
    let id = raw_id.trim();
    if id.is_empty() {
        return Ok(RevokeResolution::Unknown);
    }
    // The grant table is operator-small: one read, Rust-side prefix match
    // (no LIKE escaping questions), then one guarded UPDATE on the single
    // resolved id. The UPDATE still carries `revoked_at IS NULL`, so a
    // concurrent revoke races to one winner and the loser reads
    // already-revoked, never a double audit.
    let rows: Vec<(String, Option<String>)> = sqlx::query_as("SELECT id, revoked_at FROM grant")
        .fetch_all(&mut *conn)
        .await?;
    if let Some((full, revoked)) = rows.iter().find(|(row_id, _)| row_id == id) {
        if revoked.is_some() {
            return Ok(RevokeResolution::AlreadyRevoked(full.clone()));
        }
        let done =
            sqlx::query("UPDATE grant SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
                .bind(now_iso())
                .bind(full)
                .execute(&mut *conn)
                .await?;
        debug_assert!(done.rows_affected() <= 1);
        if done.rows_affected() == 1 {
            return Ok(RevokeResolution::Revoked(full.clone()));
        }
        return Ok(RevokeResolution::AlreadyRevoked(full.clone()));
    }
    let mut hits: Vec<&String> = rows
        .iter()
        .filter(|(row_id, _)| row_id.starts_with(id))
        .map(|(row_id, _)| row_id)
        .collect();
    hits.sort();
    match hits.as_slice() {
        [] => Ok(RevokeResolution::Unknown),
        [only] => {
            let revoked = rows
                .iter()
                .find(|(row_id, _)| row_id == *only)
                .and_then(|(_, revoked)| revoked.clone());
            if revoked.is_some() {
                return Ok(RevokeResolution::AlreadyRevoked((*only).clone()));
            }
            let done =
                sqlx::query("UPDATE grant SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
                    .bind(now_iso())
                    .bind(*only)
                    .execute(&mut *conn)
                    .await?;
            if done.rows_affected() == 1 {
                Ok(RevokeResolution::Revoked((*only).clone()))
            } else {
                Ok(RevokeResolution::AlreadyRevoked((*only).clone()))
            }
        }
        _ => Ok(RevokeResolution::Ambiguous(
            hits.into_iter().take(10).cloned().collect(),
        )),
    }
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

    async fn mint_labeled(pool: &SqlitePool, label: &str) -> GrantMeta {
        let (meta, _) = create_grant(
            pool,
            &NewGrant {
                principal_id: "p1".to_string(),
                label: label.to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint");
        meta
    }

    /// Prefix, trim, already-revoked and ambiguity: the admin channel's
    /// resolver names exactly one grant or refuses. `new_id` is random, so
    /// the test forces shared prefixes by renaming rows (ids are opaque).
    #[tokio::test]
    async fn revoke_match_resolves_prefix_and_refuses_ambiguity() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("seed principal");
        let a = mint_labeled(&pool, "a").await;
        let b = mint_labeled(&pool, "b").await;
        for (id, forced) in [(&a.id, "aa0001"), (&b.id, "aa0002")] {
            sqlx::query("UPDATE grant SET id = ? WHERE id = ?")
                .bind(forced)
                .bind(id)
                .execute(&pool)
                .await
                .expect("rename");
        }
        let mut live = pool.acquire().await.expect("conn");
        // One reborrow per call: the resolver takes `&mut SqliteConnection`
        // and `PoolConnection` derefs to it.
        macro_rules! revoke {
            ($id:expr) => {
                revoke_grant_match(&mut *live, $id).await.expect("db")
            };
        }
        // Unique prefix with surrounding whitespace revokes.
        assert_eq!(
            revoke!("  aa0001 "),
            RevokeResolution::Revoked("aa0001".to_string())
        );
        // And again reads as already-revoked, not unknown.
        assert_eq!(
            revoke!("aa0001"),
            RevokeResolution::AlreadyRevoked("aa0001".to_string())
        );
        // Shared prefix refuses without touching either row.
        assert_eq!(
            revoke!("aa"),
            RevokeResolution::Ambiguous(vec!["aa0001".to_string(), "aa0002".to_string()])
        );
        assert_eq!(revoke!("zz"), RevokeResolution::Unknown);
        assert_eq!(revoke!("   "), RevokeResolution::Unknown);
        // Exact beats prefix: aa0002 still revokes by full id.
        assert_eq!(
            revoke!("aa0002"),
            RevokeResolution::Revoked("aa0002".to_string())
        );
    }

    /// The list carries `revoked_at` once the grant is gone, so the CLI can
    /// tell a revoked grant from a live one without a second call.
    #[tokio::test]
    async fn list_shows_revoked_at_after_revoke() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("seed principal");
        let meta = mint_labeled(&pool, "gone").await;
        assert!(list_grants(&pool, Some("p1")).await.expect("db")[0]
            .revoked_at
            .is_none());
        assert!(revoke_grant(&pool, &meta.id).await.expect("db"));
        let listed = list_grants(&pool, Some("p1")).await.expect("db");
        assert_eq!(listed.len(), 1);
        assert!(listed[0].revoked_at.is_some());
    }
}
