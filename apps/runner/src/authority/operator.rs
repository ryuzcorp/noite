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
use constant_time_eq::constant_time_eq;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use sqlx::{SqliteConnection, SqlitePool};

use super::{
    bearer_digest, create_entitlement, create_principal, write_audit, AuditEntry, NewEntitlement,
    Resource, Scope,
};
use crate::credentials::master_key::MasterKey;
use crate::models::{new_id, now_iso};

/// Handoff code lifetime on `id.<base>`.
pub const CODE_TTL_SECS: i64 = 60;
/// Stateless signed hand-off state lifetime on `api.<base>`.
pub const STATE_TTL_SECS: i64 = 600;
/// Per-flow browser-bound nonce cookie prefix. Each flow gets its own cookie
/// (`__Host-noite_handoff_<sid>`) so two tabs do not overwrite each other.
pub const HANDOFF_COOKIE_PREFIX: &str = "__Host-noite_handoff_";
/// HKDF info for the stateless operator hand-off MAC key.
const HANDOFF_KEY_INFO: &[u8] = b"noite-operator-handoff-v1";
type HandoffHmac = Hmac<Sha256>;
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

/// The Noite ID user linked to one principal, if any. Empty email/name
/// fields read as `None`.
#[derive(Debug, Clone)]
pub struct LinkedIdentity {
    pub sub: String,
    pub email: Option<String>,
    pub name: Option<String>,
}

pub async fn identity_for_principal(
    pool: &SqlitePool,
    principal_id: &str,
) -> Result<Option<LinkedIdentity>, sqlx::Error> {
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT u.id, u.email, u.name FROM principal_identity pi \
         JOIN identity_user u ON u.id = pi.identity_user_id \
         WHERE pi.principal_id = ? AND u.disabled_at IS NULL",
    )
    .bind(principal_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(sub, email, name)| LinkedIdentity {
        sub,
        email: (!email.is_empty()).then_some(email),
        name: (!name.is_empty()).then_some(name),
    }))
}

/// Whether a Noite ID user is linked to a principal (for passkey-change
/// protection: linked users must verify with a passkey).
pub async fn identity_is_linked(
    pool: &SqlitePool,
    identity_user_id: &str,
) -> Result<bool, sqlx::Error> {
    let found: Option<(i64,)> =
        sqlx::query_as("SELECT 1 FROM principal_identity WHERE identity_user_id = ? LIMIT 1")
            .bind(identity_user_id)
            .fetch_optional(pool)
            .await?;
    Ok(found.is_some())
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

/// Consume every other open admin-link invitation of a principal after one
/// link invitation has been claimed, so stale links cannot revive the link
/// if the identity user is later deleted.
pub async fn consume_other_link_invitations(
    conn: &mut SqliteConnection,
    principal_id: &str,
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE operator_invitation SET consumed_at = ? \
         WHERE principal_id = ? AND label = 'link' AND consumed_at IS NULL",
    )
    .bind(now_iso())
    .bind(principal_id)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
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
// Sign-in hand-off: stateless HMAC state on api.<base>, code on id.<base>
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HandoffPayload {
    v: u8,
    flow: String,
    return_to: String,
    nonce_digest: String,
    sid: String,
    exp: i64,
    /// OIDC `max_age` requested on the originating authorize request, if any.
    max_age: Option<u64>,
    /// When the hand-off started (Unix milliseconds). `max_age = 0` requires
    /// a passkey assertion after this instant.
    iat: i64,
}

#[derive(Debug, Clone)]
pub struct HandoffState {
    pub return_to: String,
    pub nonce_digest: String,
    pub sid: String,
    pub max_age: Option<u64>,
    pub issued_at: chrono::DateTime<Utc>,
}

fn handoff_mac(master: &MasterKey, payload: &[u8]) -> HandoffHmac {
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(None, master.as_bytes())
        .expand(HANDOFF_KEY_INFO, &mut key)
        .expect("32-byte HKDF output fits SHA-256");
    let mut mac = HandoffHmac::new_from_slice(&key).expect("HMAC accepts any key length");
    mac.update(payload);
    mac
}

/// Create a stateless, HMAC-signed hand-off state bound to a per-flow
/// browser nonce cookie (`HANDOFF_COOKIE_PREFIX + sid`).
pub fn create_handoff_state(
    master: &MasterKey,
    flow: &str,
    return_to: &str,
    max_age: Option<u64>,
) -> anyhow::Result<(String, String, String)> {
    let nonce = random_token("noh_");
    let sid_bytes: [u8; 8] = rand::random();
    let sid: String = sid_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let now = Utc::now();
    let payload = HandoffPayload {
        v: 2,
        flow: flow.to_string(),
        return_to: return_to.to_string(),
        nonce_digest: digest(&nonce),
        sid: sid.clone(),
        exp: (now + Duration::seconds(STATE_TTL_SECS)).timestamp(),
        max_age,
        iat: now.timestamp_millis(),
    };
    let payload_bytes = serde_json::to_vec(&payload)?;
    let mac = handoff_mac(master, &payload_bytes).finalize().into_bytes();
    let state = format!(
        "{}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&payload_bytes),
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac)
    );
    Ok((state, nonce, sid))
}

/// Verify an HMAC-signed hand-off state without any database state. Returns
/// `None` for malformed, tampered, or expired states.
pub fn verify_handoff_state(master: &MasterKey, state: &str) -> Option<HandoffState> {
    if state.is_empty() || state.len() > 4096 {
        return None;
    }
    let (payload_part, mac_part) = state.split_once('.')?;
    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_part)
        .ok()?;
    let mac_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(mac_part)
        .ok()?;
    handoff_mac(master, &payload_bytes)
        .verify_slice(&mac_bytes)
        .ok()?;
    let payload: HandoffPayload = serde_json::from_slice(&payload_bytes).ok()?;
    if payload.v != 2
        || payload.flow.is_empty()
        || payload.sid.is_empty()
        || payload.return_to.len() > 2048
        || payload.iat <= 0
        || payload.exp <= Utc::now().timestamp()
    {
        return None;
    }
    Some(HandoffState {
        return_to: payload.return_to,
        nonce_digest: payload.nonce_digest,
        sid: payload.sid,
        max_age: payload.max_age,
        issued_at: chrono::DateTime::from_timestamp_millis(payload.iat)?,
    })
}

/// Mint a single-use, 60 s operator handoff code after the linked user has
/// authenticated on `id.<base>`. Returns `None` when the user is not linked
/// to an enabled operator principal (or is disabled).
pub async fn mint_code(
    pool: &SqlitePool,
    identity_user_id: &str,
    origin: &str,
    state_sid: &str,
    auth_time: i64,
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
         (id, code_digest, principal_id, identity_user_id, origin, state_digest, auth_time, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(digest(&code))
    .bind(&principal_id)
    .bind(identity_user_id)
    .bind(origin)
    .bind(digest(state_sid))
    .bind(auth_time)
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

/// Redeem the verified hand-off state + one-time code atomically, verify the
/// code's origin and live link, open the operator session and commit the
/// audit row. Any failure rolls back everything, so a refused attempt burns
/// neither the state nor the code.
pub async fn redeem_handoff(
    pool: &SqlitePool,
    code: &str,
    state: &HandoffState,
    origin: &str,
    nonce: &str,
    previous_session_token: Option<&str>,
) -> Result<Option<RedeemedHandoff>, sqlx::Error> {
    if code.is_empty() || code.len() > 256 || nonce.is_empty() || nonce.len() > 512 {
        return Ok(None);
    }
    let nonce_digest = digest(nonce);
    if !constant_time_eq(state.nonce_digest.as_bytes(), nonce_digest.as_bytes()) {
        return Ok(None);
    }
    // The api-origin binding: return_to must be on this exact origin.
    let origin_prefix = format!("{origin}/");
    if state.return_to != origin && !state.return_to.starts_with(&origin_prefix) {
        return Ok(None);
    }
    let now = now_iso();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let code_row: Option<(String, String, String, i64)> = sqlx::query_as(
        "SELECT id, principal_id, identity_user_id, auth_time FROM identity_operator_code \
         WHERE code_digest = ? AND origin = ? AND state_digest = ? \
           AND consumed_at IS NULL AND expires_at > ?",
    )
    .bind(digest(code))
    .bind(origin)
    .bind(digest(&state.sid))
    .bind(&now)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((code_id, principal_id, identity_user_id, auth_time)) = code_row else {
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
    let (_, session_token) =
        super::session::create_session(&mut *tx, &principal_id, auth_time).await?;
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
        return_to: state.return_to.clone(),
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
    super::session::revoke_principal_sessions(&mut *conn, principal_id).await?;
    revoke_linked_human_grants(&mut *conn, principal_id).await?;
    Ok(())
}

/// Revoke every human-bound access path except explicit `manual` grants:
/// OAuth/CLI/operator-session/project-token/pairing/OIDC-origin grants,
/// OAuth refresh families, and pending `void_login` approvals. Entitlements
/// and `manual` grants survive.
pub async fn revoke_linked_human_grants(
    conn: &mut SqliteConnection,
    principal_id: &str,
) -> Result<u64, sqlx::Error> {
    let revoked = super::grants::revoke_non_manual_grants(&mut *conn, principal_id).await?;
    sqlx::query("UPDATE void_login SET consumed = 1 WHERE principal_id = ? AND consumed = 0")
        .bind(principal_id)
        .execute(&mut *conn)
        .await?;
    Ok(revoked)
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
