//! Grant mint/revoke/list: the only writers of `grant` rows — plus the
//! entitlement ledger (`entitlement` rows), the other half of the split:
//! bearer rows are capabilities (whoever holds the token may call);
//! entitlement rows are standing (what the principal holds) and never
//! authenticate on their own. Operator invitations and `admin init` mint
//! entitlements; recovery takeover and principal disable revoke every live
//! *bearer* in the same transaction while entitlements stay, so the
//! recovered human keeps working.
//!
//! Minting generates an opaque bearer, stores only its SHA-256 digest, and
//! hands the bearer to the caller exactly once. Revocation is a synchronous
//! single-statement update, so [`super::authenticate`] observes it on the
//! very next request. Neither function audits: the caller (the admin
//! channel or the approval redemption) owns the actor context and writes
//! the audit row alongside.

use sqlx::{SqliteConnection, SqlitePool};

use super::{bearer_digest, mint_bearer, parse_scopes, scopes_json, Access, Resource, Scope};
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

/// Default origin for operator-created bearer grants: explicit admin/API
/// grants that survive human-account revocation.
pub const ORIGIN_MANUAL: &str = "manual";

/// A `grant` row without its digest: digests never leave the database.
/// `kind` tells bearers (capabilities) from entitlements (standing).
pub struct GrantMeta {
    pub id: String,
    pub principal_id: String,
    pub label: String,
    pub scopes: Vec<Scope>,
    pub resource: Resource,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
    pub created_at: String,
    pub kind: GrantKind,
}

/// Bearer rows authenticate; entitlement rows record standing only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantKind {
    Bearer,
    Entitlement,
}

impl GrantKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::Entitlement => "entitlement",
        }
    }
}

/// What [`create_entitlement`] records: standing with no bearer. The typed
/// [`Resource`] makes an under-scoped row unrepresentable, same as grants.
pub struct NewEntitlement {
    pub principal_id: String,
    pub label: String,
    pub scopes: Vec<Scope>,
    pub resource: Resource,
}

/// An `entitlement` row: what the principal holds, with no bearer attached.
#[allow(clippy::type_complexity)]
type EntitlementRow = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);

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

fn meta_from_row(row: GrantRow, kind: GrantKind) -> Option<GrantMeta> {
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
        kind,
    })
}

/// Refuse an `instance:*` scope on a non-instance resource. The typed
/// [`Resource`] cannot express this pairing as unrepresentable (a row may
/// predate the invariant), so every writer checks it: a project/target
/// grant carrying `instance:projects` would otherwise authorize nothing
/// through [`Access::allows`], but storing it at all invites confusion and
/// a future regression. Shared by [`create_grant`] and
/// [`create_entitlement`].
fn check_scopes_fit_resource(scopes: &[Scope], resource: &Resource) -> Result<(), sqlx::Error> {
    if !matches!(resource, Resource::Instance) && scopes.iter().any(Scope::is_instance) {
        return Err(sqlx::Error::Protocol(
            "instance:* scopes require an instance resource".to_string(),
        ));
    }
    Ok(())
}

/// Mint a grant: one atomic INSERT. Returns the row meta plus the bearer —
/// the only moment the bearer exists outside the caller's hands. Takes any
/// executor so callers can mint inside their own `BEGIN IMMEDIATE`
/// transaction (with the audit row) instead of autocommit.
///
/// Production mint sites pass an explicit origin via
/// [`create_grant_with_origin`]; tests still use this manual-origin wrapper.
#[cfg(test)]
pub async fn create_grant<'e, E>(
    executor: E,
    grant: &NewGrant,
) -> Result<(GrantMeta, String), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    create_grant_with_origin(executor, grant, ORIGIN_MANUAL).await
}

/// Mint a grant tagged with its origin (`oauth`, `cli_login`,
/// `operator_session`, `project_token`, `pairing`, `oidc`, `manual`,
/// `derived`, …).
/// Human-account revocation kills every non-manual origin.
pub async fn create_grant_with_origin<'e, E>(
    executor: E,
    grant: &NewGrant,
    origin: &str,
) -> Result<(GrantMeta, String), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    check_scopes_fit_resource(&grant.scopes, &grant.resource)?;
    let bearer = mint_bearer();
    let digest = bearer_digest(&bearer);
    let id = new_id();
    let now = now_iso();
    let (resource_type, project_id, target_id) = grant.resource.parts();
    let origin = if origin.trim().is_empty() {
        ORIGIN_MANUAL
    } else {
        origin.trim()
    };
    sqlx::query(
        "INSERT INTO grant (id, principal_id, label, origin, token_digest, scopes, resource_type, \
         project_id, target_id, expires_at, revoked_at, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?)",
    )
    .bind(&id)
    .bind(&grant.principal_id)
    .bind(&grant.label)
    .bind(origin)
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
            kind: GrantKind::Bearer,
        },
        bearer,
    ))
}

/// Mark a freshly minted project CI token. The marker table separates the
/// Void/Cello project-token family from every other bearer a principal holds
/// (OAuth access, login/session, admin grants), so token listings only ever
/// return minted tokens. Takes an executor so the marker commits atomically
/// with the grant row.
pub async fn mark_project_token(
    conn: &mut SqliteConnection,
    grant_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT OR IGNORE INTO project_token (grant_id, created_at) VALUES (?, ?)")
        .bind(grant_id)
        .bind(now_iso())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Whether one grant id is a minted project token.
pub async fn is_project_token(pool: &SqlitePool, grant_id: &str) -> Result<bool, sqlx::Error> {
    let found: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM project_token pt JOIN grant g ON g.id = pt.grant_id \
         WHERE pt.grant_id = ?",
    )
    .bind(grant_id)
    .fetch_one(pool)
    .await?;
    Ok(found > 0)
}

/// Every minted project-token grant id held by one principal.
pub async fn project_token_ids(
    pool: &SqlitePool,
    principal_id: &str,
) -> Result<std::collections::HashSet<String>, sqlx::Error> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT pt.grant_id FROM project_token pt JOIN grant g ON g.id = pt.grant_id \
         WHERE g.principal_id = ?",
    )
    .bind(principal_id)
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().collect())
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
    Ok(row.and_then(|row| meta_from_row(row, GrantKind::Bearer)))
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

/// Revoke the live grant holding this bearer digest: the OAuth
/// revocation endpoint's bearer path. Returns the grant id and its
/// principal for the audit row. Unknown, already-revoked, and expired
/// digests resolve to nothing (revocation stays idempotent).
pub async fn revoke_grant_by_digest(
    conn: &mut SqliteConnection,
    digest: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "UPDATE grant SET revoked_at = ? WHERE token_digest = ? AND revoked_at IS NULL \
         RETURNING id, principal_id",
    )
    .bind(now_iso())
    .bind(digest)
    .fetch_optional(conn)
    .await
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

/// Revoke by id or unique prefix, across bearer grants *and*
/// entitlements: the admin channel's resolver. Exact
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
    // Operator-small tables: one read each, Rust-side prefix match (no
    // LIKE escaping questions), then one guarded UPDATE on the single
    // resolved id. The UPDATE still carries `revoked_at IS NULL`, so a
    // concurrent revoke races to one winner and the loser reads
    // already-revoked, never a double audit.
    let mut rows: Vec<(String, String, Option<String>, GrantKind)> =
        sqlx::query_as("SELECT id, principal_id, revoked_at FROM grant")
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(
                |(id, principal_id, revoked): (String, String, Option<String>)| {
                    (id, principal_id, revoked, GrantKind::Bearer)
                },
            )
            .collect();
    let erows: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT id, principal_id, revoked_at FROM entitlement")
            .fetch_all(&mut *conn)
            .await?;
    rows.extend(
        erows
            .into_iter()
            .map(|(id, principal_id, revoked)| (id, principal_id, revoked, GrantKind::Entitlement)),
    );
    let revoke_in = |kind: GrantKind| match kind {
        GrantKind::Bearer => "UPDATE grant SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
        GrantKind::Entitlement => {
            "UPDATE entitlement SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL"
        }
    };
    if let Some((full, principal, revoked, kind)) =
        rows.iter().find(|(row_id, _, _, _)| row_id == id)
    {
        if revoked.is_some() {
            return Ok(RevokeResolution::AlreadyRevoked(full.clone()));
        }
        let done = sqlx::query(revoke_in(*kind))
            .bind(now_iso())
            .bind(full)
            .execute(&mut *conn)
            .await?;
        debug_assert!(done.rows_affected() <= 1);
        if done.rows_affected() == 1 {
            if *kind == GrantKind::Entitlement {
                super::oauth::revoke_principal_refresh_families(&mut *conn, principal).await?;
            }
            return Ok(RevokeResolution::Revoked(full.clone()));
        }
        return Ok(RevokeResolution::AlreadyRevoked(full.clone()));
    }
    let mut hits: Vec<(&String, &String, GrantKind)> = rows
        .iter()
        .filter(|(row_id, _, _, _)| row_id.starts_with(id))
        .map(|(row_id, principal, _, kind)| (row_id, principal, *kind))
        .collect();
    hits.sort_by(|a, b| a.0.cmp(b.0));
    match hits.as_slice() {
        [] => Ok(RevokeResolution::Unknown),
        [(only, principal, kind)] => {
            let revoked = rows
                .iter()
                .find(|(row_id, _, _, _)| row_id == *only)
                .and_then(|(_, _, revoked, _)| revoked.clone());
            if revoked.is_some() {
                return Ok(RevokeResolution::AlreadyRevoked((*only).clone()));
            }
            let done = sqlx::query(revoke_in(*kind))
                .bind(now_iso())
                .bind(*only)
                .execute(&mut *conn)
                .await?;
            if done.rows_affected() == 1 {
                if *kind == GrantKind::Entitlement {
                    super::oauth::revoke_principal_refresh_families(&mut *conn, principal).await?;
                }
                Ok(RevokeResolution::Revoked((*only).clone()))
            } else {
                Ok(RevokeResolution::AlreadyRevoked((*only).clone()))
            }
        }
        _ => Ok(RevokeResolution::Ambiguous(
            hits.into_iter()
                .take(10)
                .map(|(id, _, _)| (*id).clone())
                .collect(),
        )),
    }
}

/// Mint an entitlement: standing with no bearer, one atomic INSERT.
/// Invite redeem and `admin init` record what the principal holds here;
/// nothing in this row can ever authorize a call. Takes any executor so
/// callers mint inside their own `BEGIN IMMEDIATE` transaction.
pub async fn create_entitlement<'e, E>(
    executor: E,
    entitlement: &NewEntitlement,
) -> Result<GrantMeta, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    check_scopes_fit_resource(&entitlement.scopes, &entitlement.resource)?;
    let id = new_id();
    let now = now_iso();
    let (resource_type, project_id, target_id) = entitlement.resource.parts();
    sqlx::query(
        "INSERT INTO entitlement (id, principal_id, label, scopes, resource_type, \
         project_id, target_id, created_at, revoked_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL)",
    )
    .bind(&id)
    .bind(&entitlement.principal_id)
    .bind(&entitlement.label)
    .bind(scopes_json(&entitlement.scopes))
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(&now)
    .execute(executor)
    .await?;
    Ok(GrantMeta {
        id,
        principal_id: entitlement.principal_id.clone(),
        label: entitlement.label.clone(),
        scopes: entitlement.scopes.clone(),
        resource: entitlement.resource.clone(),
        expires_at: None,
        revoked_at: None,
        created_at: now,
        kind: GrantKind::Entitlement,
    })
}

/// Every live entitlement of one principal, newest first.
pub async fn entitlements_for_principal(
    pool: &SqlitePool,
    principal_id: &str,
) -> Result<Vec<GrantMeta>, sqlx::Error> {
    let rows: Vec<EntitlementRow> =
        sqlx::query_as(
            "SELECT id, principal_id, label, scopes, resource_type, project_id, target_id, revoked_at, created_at \
             FROM entitlement WHERE principal_id = ? AND revoked_at IS NULL ORDER BY created_at DESC",
        )
        .bind(principal_id)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(
                id,
                row_principal,
                label,
                scopes_json,
                resource_type,
                project_id,
                target_id,
                _,
                created_at,
            )| {
                debug_assert_eq!(row_principal, principal_id);
                Some(GrantMeta {
                    id,
                    principal_id: principal_id.to_string(),
                    label,
                    scopes: parse_scopes(&scopes_json),
                    resource: Resource::read(&resource_type, project_id, target_id)?,
                    expires_at: None,
                    revoked_at: None,
                    created_at,
                    kind: GrantKind::Entitlement,
                })
            },
        )
        .collect())
}

/// Revoke every live bearer grant of one principal: one atomic UPDATE.
/// Recovery takeover and principal disable call this in the same
/// transaction as the session revocation, so a leaked bearer dies with
/// them. Also revokes the principal's OAuth refresh families: a disabled
/// or credential-reset principal must not keep a durable refresh path.
/// Returns the revoked bearer count for the audit row. Entitlements are
/// standing, not capabilities: they stay.
pub async fn revoke_principal_grants(
    conn: &mut SqliteConnection,
    principal_id: &str,
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE grant SET revoked_at = ? WHERE principal_id = ? AND revoked_at IS NULL",
    )
    .bind(now_iso())
    .bind(principal_id)
    .execute(&mut *conn)
    .await?;
    super::oauth::revoke_principal_refresh_families(&mut *conn, principal_id).await?;
    Ok(done.rows_affected())
}

/// Revoke every live grant of a human principal except explicit `manual`
/// grants an admin created, plus its OAuth refresh families.
pub async fn revoke_non_manual_grants(
    conn: &mut SqliteConnection,
    principal_id: &str,
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE grant SET revoked_at = ? WHERE principal_id = ? AND revoked_at IS NULL \
         AND origin <> 'manual'",
    )
    .bind(now_iso())
    .bind(principal_id)
    .execute(&mut *conn)
    .await?;
    super::oauth::revoke_principal_refresh_families(&mut *conn, principal_id).await?;
    Ok(done.rows_affected())
}

/// What a principal holds: live entitlements plus live, unexpired bearer
/// grants, as [`Access`] values. Invite creation and OAuth consent
/// intersect the request against this union — never against the single
/// bearer that happened to authorize the call.
pub async fn held_access(
    pool: &SqlitePool,
    principal_id: &str,
) -> Result<Vec<Access>, sqlx::Error> {
    held_access_inner(pool, principal_id, true).await
}

/// Standing holdings for OAuth refresh issuance: live entitlements plus
/// live, non-expiring bearer grants. Expiring access grants are capabilities
/// (OAuth's own 15-minute bearers), never standing: they must not justify
/// minting or rotating a refresh family that outlives them.
pub async fn held_refresh_access(
    pool: &SqlitePool,
    principal_id: &str,
) -> Result<Vec<Access>, sqlx::Error> {
    held_access_inner(pool, principal_id, false).await
}

async fn held_access_inner(
    pool: &SqlitePool,
    principal_id: &str,
    include_expiring: bool,
) -> Result<Vec<Access>, sqlx::Error> {
    let now = now_iso();
    let mut held = Vec::new();
    for entitlement in entitlements_for_principal(pool, principal_id).await? {
        held.push(Access {
            grant_id: entitlement.id,
            principal_id: principal_id.to_string(),
            scopes: entitlement.scopes,
            resource: entitlement.resource,
            expires_at: None,
        });
    }
    let grants = list_grants(pool, Some(principal_id)).await?;
    for grant in grants {
        if grant.kind != GrantKind::Bearer {
            continue;
        }
        if grant.revoked_at.is_some() {
            continue;
        }
        if grant
            .expires_at
            .as_deref()
            .is_some_and(|exp| exp <= now.as_str())
        {
            continue;
        }
        if !include_expiring && grant.expires_at.is_some() {
            continue;
        }
        held.push(Access {
            grant_id: grant.id,
            principal_id: principal_id.to_string(),
            scopes: grant.scopes,
            resource: grant.resource,
            expires_at: grant.expires_at,
        });
    }
    Ok(held)
}

/// Every grant *and* entitlement of one principal (or all), newest
/// first, without digests. The admin channel's `grant list`.
pub async fn list_grants(
    pool: &SqlitePool,
    principal_id: Option<&str>,
) -> Result<Vec<GrantMeta>, sqlx::Error> {
    let filter = principal_id.map(str::to_string);
    let mut out: Vec<GrantMeta> = Vec::new();
    let rows: Vec<GrantRow> =
        match filter.as_deref() {
            Some(principal) => sqlx::query_as(
                "SELECT id, principal_id, label, scopes, resource_type, project_id, target_id, \
             expires_at, revoked_at, created_at FROM grant WHERE principal_id = ?",
            )
            .bind(principal)
            .fetch_all(pool)
            .await?,
            None => sqlx::query_as(
                "SELECT id, principal_id, label, scopes, resource_type, project_id, target_id, \
             expires_at, revoked_at, created_at FROM grant",
            )
            .fetch_all(pool)
            .await?,
        };
    out.extend(
        rows.into_iter()
            .filter_map(|row| meta_from_row(row, GrantKind::Bearer)),
    );
    let erows: Vec<EntitlementRow> =
        match filter.as_deref() {
            Some(principal) => sqlx::query_as(
                "SELECT id, principal_id, label, scopes, resource_type, project_id, target_id, \
             revoked_at, created_at FROM entitlement WHERE principal_id = ?",
            )
            .bind(principal)
            .fetch_all(pool)
            .await?,
            None => sqlx::query_as(
                "SELECT id, principal_id, label, scopes, resource_type, project_id, target_id, \
             revoked_at, created_at FROM entitlement",
            )
            .fetch_all(pool)
            .await?,
        };
    out.extend(erows.into_iter().filter_map(
        |(
            id,
            principal_id,
            label,
            scopes_json,
            resource_type,
            project_id,
            target_id,
            revoked_at,
            created_at,
        )| {
            Some(GrantMeta {
                id,
                principal_id,
                label,
                scopes: parse_scopes(&scopes_json),
                resource: Resource::read(&resource_type, project_id, target_id)?,
                expires_at: None,
                revoked_at,
                created_at,
                kind: GrantKind::Entitlement,
            })
        },
    ));
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(out)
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

    async fn mint_entitlement(pool: &SqlitePool, scopes: Vec<Scope>) -> GrantMeta {
        create_entitlement(
            pool,
            &NewEntitlement {
                principal_id: "p1".to_string(),
                label: "t".to_string(),
                scopes,
                resource: Resource::Instance,
            },
        )
        .await
        .expect("entitlement")
    }

    /// The list carries both kinds; entitlements never authenticate.
    #[tokio::test]
    async fn list_marks_bearer_and_entitlement_kinds() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("seed principal");
        mint_labeled(&pool, "bearer").await;
        mint_entitlement(&pool, vec![Scope::InstanceAdmin]).await;
        let listed = list_grants(&pool, Some("p1")).await.expect("db");
        assert_eq!(listed.len(), 2);
        let kinds: Vec<GrantKind> = listed.iter().map(|g| g.kind).collect();
        assert!(kinds.contains(&GrantKind::Bearer));
        assert!(kinds.contains(&GrantKind::Entitlement));
        for g in &listed {
            let _ = (&g.principal_id, &g.label, &g.revoked_at, &g.created_at);
        }
        // An entitlement digest authenticates nothing: no bearer was ever
        // minted for it, so a forged `Bearer <id>` fails closed.
        let ent = listed
            .iter()
            .find(|g| g.kind == GrantKind::Entitlement)
            .expect("entitlement");
        assert!(super::super::authenticate(&pool, &ent.id)
            .await
            .expect("db")
            .is_none());
    }

    /// Revoking by id works for both tables; `revoke_principal_grants`
    /// kills bearers only and reports the count.
    #[tokio::test]
    async fn revoke_covers_entitlements_but_bulk_kill_is_bearers_only() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("seed principal");
        let bearer = mint_labeled(&pool, "bearer").await;
        let ent = mint_entitlement(&pool, vec![Scope::ProjectRead]).await;
        assert_eq!(
            revoke_grant_match(&mut pool.acquire().await.expect("conn"), &ent.id)
                .await
                .expect("db"),
            RevokeResolution::Revoked(ent.id.clone())
        );
        let mut conn = pool.acquire().await.expect("conn");
        assert_eq!(
            revoke_principal_grants(&mut conn, "p1").await.expect("db"),
            1
        );
        // The bearer is dead; the (already revoked) entitlement stays put.
        assert!(!revoke_grant(&pool, &bearer.id).await.expect("db"));
        let listed = list_grants(&pool, Some("p1")).await.expect("db");
        assert!(listed
            .iter()
            .all(|g| g.kind == GrantKind::Entitlement || g.revoked_at.is_some()));
    }

    /// `held_access` unions live entitlements with live, unexpired bearer
    /// grants — and nothing else.
    #[tokio::test]
    async fn held_access_unions_live_holdings_only() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("seed principal");
        mint_entitlement(&pool, vec![Scope::ProjectRead]).await;
        let live = mint_labeled(&pool, "live").await;
        let dead = mint_labeled(&pool, "dead").await;
        revoke_grant(&pool, &dead.id).await.expect("db");
        let expiring = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let (temp, _) = create_grant(
            &pool,
            &NewGrant {
                principal_id: "p1".to_string(),
                label: "temp".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Instance,
                expires_at: Some(expiring),
            },
        )
        .await
        .expect("mint temporary");
        let held = held_access(&pool, "p1").await.expect("db");
        // One live entitlement plus two live bearers (the revoked bearer
        // is out); both carry `project:read` here.
        assert_eq!(held.len(), 3);
        assert!(held.iter().all(|a| a.scopes == vec![Scope::ProjectRead]));
        assert!(held.iter().any(|a| a.grant_id == live.id));
        assert!(held.iter().any(|a| a.grant_id == temp.id));
        let standing = held_refresh_access(&pool, "p1").await.expect("db");
        // Refresh issuance counts the entitlement and the non-expiring
        // bearer only: the expiring OAuth-style bearer cannot back it.
        assert_eq!(standing.len(), 2);
        assert!(standing.iter().any(|a| a.grant_id == live.id));
        assert!(!standing.iter().any(|a| a.grant_id == temp.id));
    }
}
