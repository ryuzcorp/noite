//! Operator identity link and Noite ID hand-off primitives.
//!
//! Human operator principals have no passkeys of their own: each links to
//! exactly one Noite ID user (`principal_identity`), and the Noite ID host
//! mints a short-lived single-use code bound to the API origin after the
//! user authenticates there. The runner redeems the code with the pending
//! browser state and issues its existing `__Host-noite_session` cookie.
//! Bootstrap, invitations and recovery are one-time fragment tokens that
//! create or claim the Noite ID link and its principal entitlements.

use base64::Engine as _;
use chrono::{Duration, Utc};
use sqlx::{SqliteConnection, SqlitePool};

use super::{
    bearer_digest, create_entitlement, create_principal, write_audit, AuditEntry, NewEntitlement,
    Resource, Scope,
};
use crate::models::{new_id, now_iso};

/// Handoff code lifetime on `id.<base>`.
pub const CODE_TTL_SECS: i64 = 60;
/// Pending operator sign-in state lifetime on `api.<base>`.
pub const STATE_TTL_SECS: i64 = 600;
/// Browser-bound nonce cookie tying the pending state to the browser that
/// started the hand-off.
pub const HANDOFF_COOKIE: &str = "__Host-noite_handoff";
/// Maximum live pending hand-off states kept at once.
pub const MAX_PENDING_STATES: i64 = 10_000;
/// Bootstrap pairing link lifetime.
pub const BOOTSTRAP_TTL_SECS: i64 = 30 * 60;
/// Recovery link lifetime.
pub const RECOVERY_TTL_SECS: i64 = 30 * 60;
/// Operator invitation lifetime.
pub const INVITATION_TTL_SECS: i64 = 7 * 86400;

pub(crate) fn random_token(prefix: &str) -> String {
    let bytes: [u8; 32] = rand::random();
    format!(
        "{prefix}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

fn expiry_in(secs: i64) -> String {
    (Utc::now() + Duration::seconds(secs)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn digest(value: &str) -> String {
    bearer_digest(value)
}

// ---------------------------------------------------------------------------
// Principal <-> Noite ID user link
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum LinkError {
    PrincipalUnavailable,
    AlreadyLinked,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for LinkError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// Link a live operator principal to an active Noite ID user. Both sides
/// must be unlinked: the table enforces one-to-one in both directions.
pub async fn link_identity(
    conn: &mut SqliteConnection,
    principal_id: &str,
    identity_user_id: &str,
) -> Result<(), LinkError> {
    let principal: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT kind, disabled_at FROM principal WHERE id = ?")
            .bind(principal_id)
            .fetch_optional(&mut *conn)
            .await?;
    match principal {
        Some((kind, disabled_at)) if kind == "operator" && disabled_at.is_none() => {}
        _ => return Err(LinkError::PrincipalUnavailable),
    }
    let user: Option<(Option<String>,)> =
        sqlx::query_as("SELECT disabled_at FROM identity_user WHERE id = ?")
            .bind(identity_user_id)
            .fetch_optional(&mut *conn)
            .await?;
    match user {
        Some((None,)) => {}
        _ => return Err(LinkError::PrincipalUnavailable),
    }
    let existing: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM principal_identity WHERE principal_id = ? OR identity_user_id = ? LIMIT 1",
    )
    .bind(principal_id)
    .bind(identity_user_id)
    .fetch_optional(&mut *conn)
    .await?;
    if existing.is_some() {
        return Err(LinkError::AlreadyLinked);
    }
    let inserted = sqlx::query(
        "INSERT INTO principal_identity (principal_id, identity_user_id, created_at) \
         VALUES (?, ?, ?)",
    )
    .bind(principal_id)
    .bind(identity_user_id)
    .bind(now_iso())
    .execute(&mut *conn)
    .await;
    match inserted {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().contains("UNIQUE") => Err(LinkError::AlreadyLinked),
        Err(e) => Err(LinkError::Db(e)),
    }
}

/// The enabled operator principal linked to one active Noite ID user, if any.
pub async fn principal_for_identity(
    pool: &SqlitePool,
    identity_user_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT pi.principal_id FROM principal_identity pi \
         JOIN principal p ON p.id = pi.principal_id \
         JOIN identity_user u ON u.id = pi.identity_user_id \
         WHERE pi.identity_user_id = ? AND p.kind = 'operator' \
           AND p.disabled_at IS NULL AND u.disabled_at IS NULL",
    )
    .bind(identity_user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| r.0))
}

// ---------------------------------------------------------------------------
// Operator invitations (bootstrap / admin invite / /api/v1/invites)
// ---------------------------------------------------------------------------

pub struct NewInvitation<'a> {
    /// Existing live operator principal, or `None` to create a new one.
    pub principal_id: Option<&'a str>,
    pub display: &'a str,
    pub scopes: &'a [Scope],
    pub resource: &'a Resource,
    pub label: &'a str,
    pub email: &'a str,
    pub name: &'a str,
    pub groups: &'a [String],
    pub ttl_secs: i64,
}

#[derive(Debug, Clone)]
pub struct OperatorInvitation {
    pub id: String,
    pub token: String,
    pub principal_id: String,
    pub email: String,
    pub name: String,
    pub groups: Vec<String>,
    pub created_at: String,
    pub expires_at: String,
}

/// Create an operator principal (when none is supplied), its entitlement
/// grants, and a Noite ID invitation link bound to it. Runs inside the
/// caller's transaction so the principal, grants and invitation commit
/// together.
pub async fn create_invitation(
    conn: &mut SqliteConnection,
    spec: NewInvitation<'_>,
) -> Result<OperatorInvitation, sqlx::Error> {
    let principal_id = match spec.principal_id {
        Some(id) => {
            let row: Option<(String, Option<String>)> =
                sqlx::query_as("SELECT kind, disabled_at FROM principal WHERE id = ?")
                    .bind(id)
                    .fetch_optional(&mut *conn)
                    .await?;
            match row {
                Some((kind, disabled_at)) if kind == "operator" && disabled_at.is_none() => {}
                _ => {
                    return Err(sqlx::Error::Protocol(
                        "unknown, disabled, or non-operator principal".to_string(),
                    ))
                }
            }
            id.to_string()
        }
        None => {
            let id = new_id();
            let display = spec.display.trim();
            let display = if display.is_empty() {
                "invited-operator"
            } else {
                display
            };
            create_principal(&mut *conn, &id, "operator", display).await?;
            let label = if spec.label.is_empty() {
                "invite".to_string()
            } else {
                format!("invite:{}", spec.label)
            };
            create_entitlement(
                &mut *conn,
                &NewEntitlement {
                    principal_id: id.clone(),
                    label,
                    scopes: spec.scopes.to_vec(),
                    resource: spec.resource.clone(),
                },
            )
            .await?;
            id
        }
    };
    let id = new_id();
    let token = random_token("nio_");
    let now = now_iso();
    let expires = expiry_in(spec.ttl_secs);
    sqlx::query(
        "INSERT INTO operator_invitation \
         (id, token_digest, principal_id, label, email, name, groups, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(digest(&token))
    .bind(&principal_id)
    .bind(spec.label.trim())
    .bind(spec.email.trim())
    .bind(spec.name.trim())
    .bind(serde_json::to_string(spec.groups).unwrap_or_else(|_| "[]".into()))
    .bind(&now)
    .bind(&expires)
    .execute(&mut *conn)
    .await?;
    Ok(OperatorInvitation {
        id,
        token,
        principal_id,
        email: spec.email.trim().to_string(),
        name: spec.name.trim().to_string(),
        groups: spec.groups.to_vec(),
        created_at: now,
        expires_at: expires,
    })
}

const INVITATION_COLS: &str =
    "id, token_digest, principal_id, label, email, name, groups, created_at, expires_at, consumed_at";
type InvitationRowFull = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
);

fn invitation_from_row(row: InvitationRowFull) -> OperatorInvitation {
    OperatorInvitation {
        id: row.0,
        token: String::new(),
        principal_id: row.2,
        email: row.4,
        name: row.5,
        groups: serde_json::from_str::<Vec<String>>(&row.6).unwrap_or_default(),
        created_at: row.7,
        expires_at: row.8,
        // consumed_at lives in row.9; live rows are filtered in SQL.
    }
}

pub async fn peek_invitation(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<OperatorInvitation>, sqlx::Error> {
    if token.is_empty() || token.len() > 256 {
        return Ok(None);
    }
    let sql = format!(
        "SELECT {INVITATION_COLS} FROM operator_invitation \
         WHERE token_digest = ? AND consumed_at IS NULL AND expires_at > ?"
    );
    let row: Option<InvitationRowFull> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(digest(token))
        .bind(now_iso())
        .fetch_optional(pool)
        .await?;
    Ok(row.map(invitation_from_row))
}

pub async fn consume_invitation(
    conn: &mut SqliteConnection,
    token: &str,
) -> Result<Option<OperatorInvitation>, sqlx::Error> {
    if token.is_empty() || token.len() > 256 {
        return Ok(None);
    }
    let now = now_iso();
    let sql = format!(
        "UPDATE operator_invitation SET consumed_at = ? \
         WHERE token_digest = ? AND consumed_at IS NULL AND expires_at > ? \
         RETURNING {INVITATION_COLS}"
    );
    let row: Option<InvitationRowFull> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&now)
        .bind(digest(token))
        .bind(&now)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.map(invitation_from_row))
}

/// Mark an invitation revoked (consumed) and disable an unclaimed principal.
pub async fn revoke_invitation(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let now = now_iso();
    let row: Option<(String,)> = sqlx::query_as(
        "UPDATE operator_invitation SET consumed_at = ? \
         WHERE id = ? AND consumed_at IS NULL RETURNING principal_id",
    )
    .bind(&now)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((principal_id,)) = row else {
        return Ok(None);
    };
    let linked: Option<(i64,)> =
        sqlx::query_as("SELECT 1 FROM principal_identity WHERE principal_id = ?")
            .bind(&principal_id)
            .fetch_optional(&mut *conn)
            .await?;
    if linked.is_none() {
        sqlx::query("UPDATE principal SET disabled_at = COALESCE(disabled_at, ?) WHERE id = ?")
            .bind(&now)
            .bind(&principal_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(Some(principal_id))
}

// ---------------------------------------------------------------------------
// Sign-in hand-off: pending state on api.<base>, code on id.<base>
// ---------------------------------------------------------------------------

pub async fn create_auth_state(
    pool: &SqlitePool,
    return_to: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let state = random_token("nos_");
    let nonce = random_token("noh_");
    let now = now_iso();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM operator_auth_state WHERE expires_at <= ?")
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    let pending: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM operator_auth_state WHERE consumed_at IS NULL AND expires_at > ?",
    )
    .bind(&now)
    .fetch_one(&mut *tx)
    .await?;
    if pending.0 >= MAX_PENDING_STATES {
        tx.rollback().await.ok();
        return Ok(None);
    }
    sqlx::query(
        "INSERT INTO operator_auth_state \
         (state_digest, nonce_digest, return_to, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(digest(&state))
    .bind(digest(&nonce))
    .bind(return_to)
    .bind(&now)
    .bind(expiry_in(STATE_TTL_SECS))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((state, nonce)))
}

/// Mint a single-use, 60 s operator handoff code after the linked user has
/// authenticated on `id.<base>`. Returns `None` when the user is not linked
/// to an enabled operator principal (or is disabled).
pub async fn mint_code(
    pool: &SqlitePool,
    identity_user_id: &str,
    origin: &str,
) -> Result<Option<String>, sqlx::Error> {
    let Some(principal_id) = principal_for_identity(pool, identity_user_id).await? else {
        return Ok(None);
    };
    let id = new_id();
    let code = random_token("noc_");
    let now = now_iso();
    sqlx::query("DELETE FROM identity_operator_code WHERE expires_at <= ?")
        .bind(&now)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO identity_operator_code \
         (id, code_digest, principal_id, identity_user_id, origin, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(digest(&code))
    .bind(&principal_id)
    .bind(identity_user_id)
    .bind(origin)
    .bind(&now)
    .bind(expiry_in(CODE_TTL_SECS))
    .execute(pool)
    .await?;
    Ok(Some(code))
}

pub struct RedeemedHandoff {
    pub session_token: String,
    pub return_to: String,
}

/// Redeem the pending state + one-time code atomically, verify the code's
/// origin and live link, open the operator session and commit the audit
/// row. Any failure rolls back everything, so a refused attempt burns
/// neither the state nor the code.
pub async fn redeem_handoff(
    pool: &SqlitePool,
    code: &str,
    state: &str,
    origin: &str,
    nonce: &str,
    previous_session_token: Option<&str>,
) -> Result<Option<RedeemedHandoff>, sqlx::Error> {
    if code.is_empty()
        || code.len() > 256
        || state.is_empty()
        || state.len() > 512
        || nonce.is_empty()
        || nonce.len() > 512
    {
        return Ok(None);
    }
    let now = now_iso();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let state_row: Option<(String,)> = sqlx::query_as(
        "UPDATE operator_auth_state SET consumed_at = ? \
         WHERE state_digest = ? AND nonce_digest = ? \
           AND consumed_at IS NULL AND expires_at > ? \
         RETURNING return_to",
    )
    .bind(&now)
    .bind(digest(state))
    .bind(digest(nonce))
    .bind(&now)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((return_to,)) = state_row else {
        tx.rollback().await.ok();
        return Ok(None);
    };
    let code_row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT id, principal_id, identity_user_id FROM identity_operator_code \
         WHERE code_digest = ? AND origin = ? AND consumed_at IS NULL AND expires_at > ?",
    )
    .bind(digest(code))
    .bind(origin)
    .bind(&now)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((code_id, principal_id, identity_user_id)) = code_row else {
        tx.rollback().await.ok();
        return Ok(None);
    };
    let live: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM principal_identity pi \
         JOIN principal p ON p.id = pi.principal_id \
         JOIN identity_user u ON u.id = pi.identity_user_id \
         WHERE pi.principal_id = ? AND pi.identity_user_id = ? \
           AND p.kind = 'operator' AND p.disabled_at IS NULL AND u.disabled_at IS NULL",
    )
    .bind(&principal_id)
    .bind(&identity_user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if live.is_none() {
        tx.rollback().await.ok();
        return Ok(None);
    }
    let claimed = sqlx::query(
        "UPDATE identity_operator_code SET consumed_at = ? WHERE id = ? AND consumed_at IS NULL",
    )
    .bind(&now)
    .bind(&code_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if claimed != 1 {
        tx.rollback().await.ok();
        return Ok(None);
    }
    let (_, session_token) = super::session::create_session(&mut *tx, &principal_id).await?;
    if let Some(previous) = previous_session_token.filter(|t| !t.trim().is_empty()) {
        sqlx::query(
            "UPDATE auth_session SET revoked_at = ? \
             WHERE token_digest = ? AND revoked_at IS NULL",
        )
        .bind(&now)
        .bind(digest(previous.trim()))
        .execute(&mut *tx)
        .await?;
    }
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: principal_id.clone(),
            grant_id: String::new(),
            action: "auth.login".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: Vec::new(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    tx.commit().await?;
    Ok(Some(RedeemedHandoff {
        session_token,
        return_to,
    }))
}

// ---------------------------------------------------------------------------
// Recovery
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RecoveryView {
    pub principal_id: String,
    pub identity_user_id: String,
}

pub async fn create_recovery(
    conn: &mut SqliteConnection,
    principal_id: &str,
    identity_user_id: &str,
) -> Result<(String, String, String), sqlx::Error> {
    let id = new_id();
    let token = random_token("nor_");
    let now = now_iso();
    let expires = expiry_in(RECOVERY_TTL_SECS);
    sqlx::query(
        "INSERT INTO identity_recovery \
         (id, token_digest, principal_id, identity_user_id, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(digest(&token))
    .bind(principal_id)
    .bind(identity_user_id)
    .bind(&now)
    .bind(&expires)
    .execute(&mut *conn)
    .await?;
    Ok((id, token, expires))
}

pub async fn peek_recovery(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<RecoveryView>, sqlx::Error> {
    if token.is_empty() || token.len() > 256 {
        return Ok(None);
    }
    let row: Option<(String, String, String, String)> = sqlx::query_as(
        "SELECT id, principal_id, identity_user_id, expires_at FROM identity_recovery \
         WHERE token_digest = ? AND consumed_at IS NULL AND expires_at > ?",
    )
    .bind(digest(token))
    .bind(now_iso())
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(_id, principal_id, identity_user_id, _expires_at)| RecoveryView {
            principal_id,
            identity_user_id,
        },
    ))
}

pub async fn consume_recovery(
    conn: &mut SqliteConnection,
    token: &str,
) -> Result<Option<RecoveryView>, sqlx::Error> {
    if token.is_empty() || token.len() > 256 {
        return Ok(None);
    }
    let now = now_iso();
    let row: Option<(String, String, String, String)> = sqlx::query_as(
        "UPDATE identity_recovery SET consumed_at = ? \
         WHERE token_digest = ? AND consumed_at IS NULL AND expires_at > ? \
         RETURNING id, principal_id, identity_user_id, expires_at",
    )
    .bind(&now)
    .bind(digest(token))
    .bind(&now)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(
        |(_id, principal_id, identity_user_id, _expires_at)| RecoveryView {
            principal_id,
            identity_user_id,
        },
    ))
}

/// Noite ID takeover rules on recovery: remove every old passkey and
/// consent, revoke every identity/access/refresh/edge session, kill the
/// linked operator's runner sessions plus its OAuth/CLI grants, and
/// invalidate every other pending recovery link. Entitlements and manual
/// grants stay.
pub async fn apply_recovery_takeover(
    conn: &mut SqliteConnection,
    identity_user_id: &str,
    principal_id: &str,
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    for delete in [
        "DELETE FROM identity_passkey WHERE user_id = ?",
        "DELETE FROM identity_consent WHERE user_id = ?",
        "DELETE FROM identity_edge_consent WHERE user_id = ?",
    ] {
        sqlx::query(delete)
            .bind(identity_user_id)
            .execute(&mut *conn)
            .await?;
    }
    for sql in [
        "UPDATE identity_session SET revoked_at = COALESCE(revoked_at, ?) WHERE user_id = ?",
        "UPDATE identity_access_token SET revoked_at = COALESCE(revoked_at, ?) WHERE user_id = ?",
        "UPDATE identity_refresh_token SET revoked_at = COALESCE(revoked_at, ?) WHERE user_id = ?",
        "UPDATE identity_edge_session SET revoked_at = COALESCE(revoked_at, ?) WHERE user_id = ?",
    ] {
        sqlx::query(sql)
            .bind(&now)
            .bind(identity_user_id)
            .execute(&mut *conn)
            .await?;
    }
    revoke_linked_human_access(&mut *conn, principal_id).await?;
    sqlx::query(
        "UPDATE identity_recovery SET consumed_at = COALESCE(consumed_at, ?) \
         WHERE (identity_user_id = ? OR principal_id = ?) AND consumed_at IS NULL",
    )
    .bind(&now)
    .bind(identity_user_id)
    .bind(principal_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Revoke every human-bound access path of a linked principal while
/// leaving manual grants and entitlements intact: runner sessions, OAuth
/// access grants and refresh families, Void CLI/login/operator-session
/// grants, and pending `void_login` approvals.
pub async fn revoke_linked_human_access(
    conn: &mut SqliteConnection,
    principal_id: &str,
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    super::session::revoke_principal_sessions(&mut *conn, principal_id).await?;
    sqlx::query(
        "UPDATE grant SET revoked_at = ? WHERE principal_id = ? AND revoked_at IS NULL \
         AND (label LIKE 'oauth %' OR label LIKE 'void cli%' OR label = 'void operator session')",
    )
    .bind(&now)
    .bind(principal_id)
    .execute(&mut *conn)
    .await?;
    super::oauth::revoke_principal_refresh_families(&mut *conn, principal_id).await?;
    sqlx::query("UPDATE void_login SET consumed = 1 WHERE principal_id = ? AND consumed = 0")
        .bind(principal_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Revoke every live grant and session of a principal (account takeover):
/// unlike [`revoke_linked_human_access`], this also kills manual bearers.
pub async fn revoke_all_principal_access(
    conn: &mut SqliteConnection,
    principal_id: &str,
) -> Result<(), sqlx::Error> {
    super::session::revoke_principal_sessions(&mut *conn, principal_id).await?;
    super::grants::revoke_principal_grants(&mut *conn, principal_id).await?;
    sqlx::query("UPDATE void_login SET consumed = 1 WHERE principal_id = ? AND consumed = 0")
        .bind(principal_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Test-only: link an operator principal to a fresh Noite ID user so the
/// session join check passes. Idempotent for repeated setup helpers.
#[cfg(test)]
pub async fn link_test_identity(pool: &SqlitePool, principal_id: &str) -> String {
    let existing: Option<(String,)> =
        sqlx::query_as("SELECT identity_user_id FROM principal_identity WHERE principal_id = ?")
            .bind(principal_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    if let Some((id,)) = existing {
        return id;
    }
    let user = crate::identity::store::create_user(pool, "", true, "", "test operator")
        .await
        .expect("test identity user");
    let mut conn = pool.acquire().await.expect("test identity link conn");
    link_identity(&mut conn, principal_id, &user.id)
        .await
        .expect("test identity link");
    user.id
}
