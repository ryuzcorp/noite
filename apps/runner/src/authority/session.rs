//! Enrollment/recovery/invite tokens, WebAuthn ceremonies, and runner
//! sessions (SPEC-V2 §4.4).
//!
//! ## Slice-2 seam
//!
//! Slice 2 (the OAuth 2.1 authorization server) consumes this module, it
//! does not reach past it: [`load_session`] resolves a session cookie to an
//! identified principal, [`principal_info`] reports standing, and
//! [`live_grants_for_principal`] supplies the held scopes the consent page
//! intersects the request against. Sessions authorize `/auth` and `/oauth`
//! only — never `/api/v1` API calls, which stay bearer-only and CSRF-free.

use sqlx::{SqliteConnection, SqlitePool};

use super::{
    bearer_digest, parse_scopes, scopes_json, write_audit, AuditEntry, GrantMeta, Resource, Scope,
};
use crate::models::{new_id, now_iso};

// ---------------------------------------------------------------------------
// Timeouts (SPEC-V2 §4.4)
// ---------------------------------------------------------------------------

/// Idle expiry: 12 h without a session-authorized request.
pub const SESSION_IDLE_SECS: i64 = 12 * 3600;
/// Absolute expiry: 7 d after creation, no matter the activity.
pub const SESSION_ABSOLUTE_SECS: i64 = 7 * 86400;
/// Enrollment and recovery links live 30 min.
pub const ENROLL_TTL_SECS: i64 = 1800;
pub const RECOVER_TTL_SECS: i64 = 1800;
/// Operator invites live 7 d.
pub const INVITE_TTL_SECS: i64 = 7 * 86400;
/// A WebAuthn ceremony must complete within 5 min of its options.
pub const CHALLENGE_TTL_SECS: i64 = 300;

/// The session cookie name. `__Host-` requires Secure + Path=/ + no Domain,
/// which the setter in `api::farol_auth` always sends together.
pub const SESSION_COOKIE: &str = "__Host-noite_session";

// ---------------------------------------------------------------------------
// One-time tokens (enrollment / recovery / invite)
// ---------------------------------------------------------------------------

/// Token kinds, with their distinct wire prefixes so a leaked value is
/// recognizable in a log without being a searchable secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Enroll,
    Recover,
    Invite,
}

impl TokenKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Enroll => "enroll",
            Self::Recover => "recover",
            Self::Invite => "invite",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Enroll => "ne_",
            Self::Recover => "nr_",
            Self::Invite => "ni_",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "enroll" => Some(Self::Enroll),
            "recover" => Some(Self::Recover),
            "invite" => Some(Self::Invite),
            _ => None,
        }
    }
}

/// A live (unconsumed, unexpired) token as redemption sees it.
pub struct TokenView {
    // REMAINDER (slice 2, OAuth consent): the id and kind travel with the
    // view so the authorization server can tell enroll/recover/invite flows
    // apart without re-reading the row.
    #[allow(dead_code)]
    pub id: String,
    #[allow(dead_code)]
    pub kind: TokenKind,
    /// The enrolling principal (enroll/recover). Invites carry none: the
    /// principal is created at redemption.
    pub principal_id: Option<String>,
    /// Invites only: the exact grant to mint.
    pub scopes: Vec<Scope>,
    pub resource: Option<Resource>,
    pub label: String,
    pub expires_at: String,
}

/// Why redemption refused a token.
#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    #[error("token not found")]
    NotFound,
    #[error("token already used")]
    Consumed,
    #[error("token expired")]
    Expired,
    #[error("token is for a different purpose")]
    WrongKind,
    #[error("principal is disabled or not an operator")]
    PrincipalGone,
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

fn mint_token_value(prefix: &str) -> String {
    let bytes: [u8; 32] = rand::random();
    let mut out = String::with_capacity(prefix.len() + 64);
    out.push_str(prefix);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Mint a one-time token. Returns the public id plus the token value — the
/// only moment the value exists outside the caller's hands. The value is
/// fragment-borne in enrollment URLs, so it never reaches the server in a
/// Referer or a log; only its digest is stored. Takes any executor so the
/// admin channel mints inside its `BEGIN IMMEDIATE` transaction.
pub async fn mint_token<'e, E>(
    executor: E,
    kind: TokenKind,
    principal_id: Option<&str>,
    scopes: &[Scope],
    resource: Option<&Resource>,
    ttl_secs: i64,
    label: &str,
) -> Result<(String, String), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let id = new_id();
    let token = mint_token_value(kind.prefix());
    let now = now_iso();
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(ttl_secs)).to_rfc3339();
    let (resource_type, project_id, target_id) = match resource {
        Some(r) => {
            let (t, p, tg) = r.parts();
            (
                Some(t.to_string()),
                p.map(str::to_owned),
                tg.map(str::to_owned),
            )
        }
        None => (None, None, None),
    };
    sqlx::query(
        "INSERT INTO auth_token \
         (id, token_digest, kind, principal_id, scopes, resource_type, project_id, target_id, label, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(bearer_digest(&token))
    .bind(kind.as_str())
    .bind(principal_id)
    .bind(scopes_json(scopes))
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(label)
    .bind(&now)
    .bind(&expires)
    .execute(executor)
    .await?;
    Ok((id, token))
}

/// Read a token without consuming it (options endpoints validate before a
/// ceremony starts). Returns `None` for unknown, consumed, or expired
/// values, or when the kind does not match.
pub async fn peek_token(
    pool: &SqlitePool,
    token: &str,
    want: TokenKind,
) -> Result<Option<TokenView>, sqlx::Error> {
    let row: Option<TokenRow> = sqlx::query_as(
        "SELECT id, kind, principal_id, scopes, resource_type, project_id, target_id, label, expires_at, consumed_at \
         FROM auth_token WHERE token_digest = ?",
    )
    .bind(bearer_digest(token))
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    view_if_live(row, want, &now_iso())
}

type TokenRow = (
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
);

fn view_if_live(
    row: TokenRow,
    want: TokenKind,
    now: &str,
) -> Result<Option<TokenView>, sqlx::Error> {
    if row.9.is_some() || row.8.as_str() <= now {
        return Ok(None);
    }
    let Some(kind) = TokenKind::parse(&row.1) else {
        return Ok(None);
    };
    if kind != want {
        return Ok(None);
    }
    let resource = match (&row.4, &row.5, &row.6) {
        (None, None, None) => None,
        (Some(t), p, tg) => Resource::read(t, p.clone(), tg.clone()),
        _ => None,
    };
    // A row the writers cannot produce: fail closed.
    if row.4.is_some() && resource.is_none() {
        return Ok(None);
    }
    Ok(Some(TokenView {
        id: row.0,
        kind,
        principal_id: row.2,
        scopes: parse_scopes(&row.3),
        resource,
        label: row.7,
        expires_at: row.8,
    }))
}

/// Atomically consume a token: one `UPDATE … WHERE live` claims it, so two
/// concurrent redemptions cannot both win. On success returns the view the
/// caller redeems (enroll the passkey, mint the invite grant). Fails closed
/// when the bound principal is gone or disabled — a token for a disabled
/// principal is dead, never redeemable.
///
/// Takes the caller's connection (already inside `BEGIN IMMEDIATE` on every
/// path): the claim, the redemption writes, and the audit row commit
/// together.
pub async fn consume_token(
    conn: &mut SqliteConnection,
    token: &str,
    want: TokenKind,
) -> Result<TokenView, TokenError> {
    let now = now_iso();
    let digest = bearer_digest(token);
    // The kind rides in the claim predicate: probing a token under the
    // wrong kind neither consumes it nor learns anything beyond "no".
    let claimed = sqlx::query(
        "UPDATE auth_token SET consumed_at = ? \
         WHERE token_digest = ? AND kind = ? AND consumed_at IS NULL AND expires_at > ?",
    )
    .bind(&now)
    .bind(&digest)
    .bind(want.as_str())
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    if claimed.rows_affected() == 0 {
        let state: Option<(Option<String>, String, String)> = sqlx::query_as(
            "SELECT consumed_at, expires_at, kind FROM auth_token WHERE token_digest = ?",
        )
        .bind(&digest)
        .fetch_optional(&mut *conn)
        .await?;
        return Err(match state {
            None => TokenError::NotFound,
            Some((Some(_), _, _)) => TokenError::Consumed,
            Some((None, _, kind)) if kind != want.as_str() => TokenError::WrongKind,
            Some((None, expires, _)) if expires <= now => TokenError::Expired,
            // Live under our kind but the claim lost: a concurrent
            // redemption won between the UPDATE and the re-read.
            _ => TokenError::Consumed,
        });
    }
    let row: Option<TokenRow> = sqlx::query_as(
        "SELECT id, kind, principal_id, scopes, resource_type, project_id, target_id, label, expires_at, consumed_at \
         FROM auth_token WHERE token_digest = ?",
    )
    .bind(&digest)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Err(TokenError::NotFound);
    };
    // Our own claim set `consumed_at`, so the consumed/expiry gates are
    // already enforced by the claim above — but never the kind gate or the
    // principal-standing gate.
    let kind = TokenKind::parse(&row.1).ok_or(TokenError::WrongKind)?;
    if kind != want {
        return Err(TokenError::WrongKind);
    }
    let resource = match (&row.4, &row.5, &row.6) {
        (None, None, None) => None,
        (Some(t), p, tg) => Resource::read(t, p.clone(), tg.clone()),
        _ => None,
    };
    if row.4.is_some() && resource.is_none() {
        return Err(TokenError::WrongKind);
    }
    let view = TokenView {
        id: row.0.clone(),
        kind,
        principal_id: row.2.clone(),
        scopes: parse_scopes(&row.3),
        resource,
        label: row.7.clone(),
        expires_at: row.8.clone(),
    };
    if let Some(principal_id) = &view.principal_id {
        let standing: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT kind, disabled_at FROM principal WHERE id = ?")
                .bind(principal_id)
                .fetch_optional(&mut *conn)
                .await?;
        match standing {
            Some((kind, None)) if kind == "operator" => {}
            _ => return Err(TokenError::PrincipalGone),
        }
    }
    Ok(view)
}

// ---------------------------------------------------------------------------
// WebAuthn ceremonies
// ---------------------------------------------------------------------------

/// Ceremony kinds the challenge table tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengeKind {
    Register,
    Login,
}

impl ChallengeKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Login => "login",
        }
    }
}

type ChallengeRow = (
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
);

/// A live ceremony as the complete endpoint sees it.
pub struct ChallengeView {
    // REMAINDER (slice 2): the authorization server resolves the challenge
    // row it is completing against.
    #[allow(dead_code)]
    pub id: String,
    pub kind: ChallengeKind,
    /// Registration only (enroll/recover): the enrolling principal. Invite
    /// ceremonies bind the invite token instead; their principal is created
    /// at redemption.
    pub principal_id: Option<String>,
    /// Registration only: the enrollment/recovery/invite token digest this
    /// ceremony was issued under.
    // REMAINDER (slice 2): binds the OAuth ceremony to its invite token.
    #[allow(dead_code)]
    pub token_digest: Option<String>,
    /// The exact challenge bytes issued (decoded from the stored base64url).
    pub challenge: Vec<u8>,
    pub rp_id: String,
    pub origin: String,
}

/// Why a ceremony completion refused.
#[derive(Debug, thiserror::Error)]
pub enum ChallengeError {
    #[error("ceremony not found")]
    NotFound,
    #[error("ceremony already completed")]
    Consumed,
    #[error("ceremony expired")]
    Expired,
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Reserve a ceremony: returns the id plus the exact base64url challenge
/// the browser must sign. Single use, 5-minute TTL, consumed atomically.
pub async fn create_challenge<'e, E>(
    executor: E,
    kind: ChallengeKind,
    principal_id: Option<&str>,
    token_digest: Option<&str>,
    rp_id: &str,
    origin: &str,
) -> Result<(String, String), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let bytes: [u8; 32] = rand::random();
    let challenge = URL_SAFE_NO_PAD.encode(bytes);
    let id = new_id();
    let now = now_iso();
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(CHALLENGE_TTL_SECS)).to_rfc3339();
    sqlx::query(
        "INSERT INTO webauthn_challenge \
         (id, kind, principal_id, token_digest, challenge, rp_id, origin, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(kind.as_str())
    .bind(principal_id)
    .bind(token_digest)
    .bind(&challenge)
    .bind(rp_id)
    .bind(origin)
    .bind(&now)
    .bind(&expires)
    .execute(executor)
    .await?;
    Ok((id, challenge))
}

/// Atomically claim a ceremony for completion. Concurrent completions of
/// the same ceremony cannot both win; the loser reads its terminal state.
pub async fn consume_challenge(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<ChallengeView, ChallengeError> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let now = now_iso();
    let claimed = sqlx::query(
        "UPDATE webauthn_challenge SET consumed_at = ? \
         WHERE id = ? AND consumed_at IS NULL AND expires_at > ?",
    )
    .bind(&now)
    .bind(id)
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    if claimed.rows_affected() == 0 {
        let state: Option<(Option<String>, String)> =
            sqlx::query_as("SELECT consumed_at, expires_at FROM webauthn_challenge WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
        return Err(match state {
            None => ChallengeError::NotFound,
            Some((Some(_), _)) => ChallengeError::Consumed,
            _ => ChallengeError::Expired,
        });
    }
    let row: Option<ChallengeRow> = sqlx::query_as(
        "SELECT kind, principal_id, token_digest, challenge, rp_id, origin \
             FROM webauthn_challenge WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((kind, principal_id, token_digest, challenge_b64, rp_id, origin)) = row else {
        return Err(ChallengeError::NotFound);
    };
    let kind = match kind.as_str() {
        "register" => ChallengeKind::Register,
        "login" => ChallengeKind::Login,
        _ => return Err(ChallengeError::NotFound),
    };
    let challenge = URL_SAFE_NO_PAD
        .decode(challenge_b64.as_bytes())
        .map_err(|_| ChallengeError::NotFound)?;
    Ok(ChallengeView {
        id: id.to_string(),
        kind,
        principal_id,
        token_digest,
        challenge,
        rp_id,
        origin,
    })
}

/// Read-only look at a ceremony: kind plus the bound principal, without
/// consuming it. Complete endpoints use this for per-principal rate
/// limiting before the atomic claim; the claim itself still happens inside
/// the redemption transaction, so a peek-then-consume race only costs the
/// loser a retryable `invalid_ceremony`.
pub async fn peek_challenge(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(ChallengeKind, Option<String>)>, sqlx::Error> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT kind, principal_id FROM webauthn_challenge \
         WHERE id = ? AND consumed_at IS NULL AND expires_at > ?",
    )
    .bind(id)
    .bind(now_iso())
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(kind, principal_id)| {
        let kind = match kind.as_str() {
            "register" => ChallengeKind::Register,
            "login" => ChallengeKind::Login,
            _ => return None,
        };
        Some((kind, principal_id))
    }))
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

type SessionLookupRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
);

/// A valid session as the session middleware sees it.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub principal_id: String,
    pub principal_kind: String,
    pub principal_display: String,
}

/// A principal's standing, for the slice-2 consent page.
#[derive(Debug, Clone)]
pub struct PrincipalInfo {
    // REMAINDER (slice 2): the consent page links the principal row.
    #[allow(dead_code)]
    pub id: String,
    pub kind: String,
    pub display: String,
    pub disabled: bool,
}

fn mint_session_token() -> String {
    let bytes: [u8; 32] = rand::random();
    let mut out = String::with_capacity(67);
    out.push_str("ns_");
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Open a session for a live operator principal. Returns the session id
/// plus the cookie value — the only moment the value exists outside the
/// caller's hands. Takes any executor so login commits inside the caller's
/// transaction.
pub async fn create_session<'e, E>(
    executor: E,
    principal_id: &str,
) -> Result<(String, String), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let id = new_id();
    let token = mint_session_token();
    let now = now_iso();
    sqlx::query(
        "INSERT INTO auth_session (id, principal_id, token_digest, created_at, last_seen_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(principal_id)
    .bind(bearer_digest(&token))
    .bind(&now)
    .bind(&now)
    .execute(executor)
    .await?;
    Ok((id, token))
}

/// Resolve a session cookie value. `None` covers unknown, revoked,
/// idle-expired, absolute-expired, and disabled-principal sessions alike —
/// a session failure is never distinguished from a missing one. A valid hit
/// touches `last_seen_at` (idle is activity-relative, not creation-relative).
pub async fn load_session(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<SessionInfo>, sqlx::Error> {
    let digest = bearer_digest(token.trim());
    let row: Option<SessionLookupRow> =
        sqlx::query_as(
            "SELECT s.id, s.principal_id, s.created_at, s.last_seen_at, p.kind, p.display, p.disabled_at \
             FROM auth_session s JOIN principal p ON p.id = s.principal_id \
             WHERE s.token_digest = ? AND s.revoked_at IS NULL",
        )
        .bind(&digest)
        .fetch_optional(pool)
        .await?;
    let Some((session_id, principal_id, created_at, last_seen_at, kind, display, disabled_at)) =
        row
    else {
        return Ok(None);
    };
    if disabled_at.is_some() {
        return Ok(None);
    }
    let now = chrono::Utc::now();
    let idle_cutoff = (now - chrono::Duration::seconds(SESSION_IDLE_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    let absolute_cutoff = (now - chrono::Duration::seconds(SESSION_ABSOLUTE_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    // ISO-8601 UTC stamps compare lexicographically.
    if last_seen_at <= idle_cutoff || created_at <= absolute_cutoff {
        return Ok(None);
    }
    sqlx::query("UPDATE auth_session SET last_seen_at = ? WHERE id = ?")
        .bind(now_iso())
        .bind(&session_id)
        .execute(pool)
        .await?;
    Ok(Some(SessionInfo {
        session_id,
        principal_id,
        principal_kind: kind,
        principal_display: display,
    }))
}

/// Revoke one session (logout). Idempotent: a missing session is already
/// gone, which is the goal state.
pub async fn revoke_session<'e, E>(executor: E, session_id: &str) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query("UPDATE auth_session SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
        .bind(now_iso())
        .bind(session_id)
        .execute(executor)
        .await?;
    Ok(())
}

/// Revoke every live session of a principal (disable, passkey removal,
/// break-glass recovery). Returns the revoked count for the audit trail.
pub async fn revoke_principal_sessions<'e, E>(
    executor: E,
    principal_id: &str,
) -> Result<u64, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let done = sqlx::query(
        "UPDATE auth_session SET revoked_at = ? WHERE principal_id = ? AND revoked_at IS NULL",
    )
    .bind(now_iso())
    .bind(principal_id)
    .execute(executor)
    .await?;
    Ok(done.rows_affected())
}

/// A principal's standing, or `None` when unknown.
pub async fn principal_info(
    pool: &SqlitePool,
    principal_id: &str,
) -> Result<Option<PrincipalInfo>, sqlx::Error> {
    let row: Option<(String, String, String, Option<String>)> =
        sqlx::query_as("SELECT id, kind, display, disabled_at FROM principal WHERE id = ?")
            .bind(principal_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(id, kind, display, disabled_at)| PrincipalInfo {
        id,
        kind,
        display,
        disabled: disabled_at.is_some(),
    }))
}

/// Disable a principal: marks the row and revokes every live session and
/// every live bearer grant synchronously, auditing the counts.
/// Entitlements stay: disabling removes the ability to call, not the
/// record of what the principal holds. Returns whether the row was live.
pub async fn disable_principal(
    conn: &mut SqliteConnection,
    actor: &str,
    principal_id: &str,
) -> Result<bool, sqlx::Error> {
    let done =
        sqlx::query("UPDATE principal SET disabled_at = ? WHERE id = ? AND disabled_at IS NULL")
            .bind(now_iso())
            .bind(principal_id)
            .execute(&mut *conn)
            .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    let revoked_sessions = revoke_principal_sessions(&mut *conn, principal_id).await?;
    let revoked_grants = super::grants::revoke_principal_grants(&mut *conn, principal_id).await?;
    write_audit(
        &mut *conn,
        &AuditEntry {
            actor_id: actor.to_string(),
            grant_id: String::new(),
            action: "principal.disable".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: Vec::new(),
            outcome: format!(
                "ok revoked_grants={revoked_grants} revoked_sessions={revoked_sessions}"
            ),
        },
    )
    .await?;
    Ok(true)
}

/// Re-enable a principal. Sessions revoked while disabled stay revoked —
/// re-enabling never resurrects them.
pub async fn enable_principal(
    conn: &mut SqliteConnection,
    actor: &str,
    principal_id: &str,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("UPDATE principal SET disabled_at = NULL WHERE id = ?")
        .bind(principal_id)
        .execute(&mut *conn)
        .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    write_audit(
        &mut *conn,
        &AuditEntry {
            actor_id: actor.to_string(),
            grant_id: String::new(),
            action: "principal.enable".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: Vec::new(),
            outcome: "ok".to_string(),
        },
    )
    .await?;
    Ok(true)
}

/// Every live grant of a principal (unrevoked, unexpired), without digests:
/// the slice-2 consent page intersects the OAuth request against these.
#[allow(dead_code)]
pub async fn live_grants_for_principal(
    pool: &SqlitePool,
    principal_id: &str,
) -> Result<Vec<GrantMeta>, sqlx::Error> {
    super::grants::list_grants(pool, Some(principal_id)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::create_principal;
    use crate::db::connect;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority-session");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    async fn operator(pool: &SqlitePool) -> String {
        let id = new_id();
        create_principal(pool, &id, "operator", "op")
            .await
            .expect("principal");
        id
    }

    #[tokio::test]
    async fn token_single_use_and_concurrent_consume() {
        let (pool, _guard) = pool().await;
        let principal = operator(&pool).await;
        let (_id, token) = mint_token(
            &pool,
            TokenKind::Enroll,
            Some(&principal),
            &[],
            None,
            ENROLL_TTL_SECS,
            "",
        )
        .await
        .expect("mint");
        // Visible before redemption.
        let peek = peek_token(&pool, &token, TokenKind::Enroll)
            .await
            .expect("peek");
        assert!(peek.is_some());
        // Ten concurrent redemptions: exactly one wins.
        let mut tasks = Vec::new();
        for _ in 0..10 {
            let pool = pool.clone();
            let token = token.clone();
            tasks.push(tokio::spawn(async move {
                let mut conn = pool.acquire().await.expect("conn");
                consume_token(&mut conn, &token, TokenKind::Enroll)
                    .await
                    .is_ok()
            }));
        }
        let mut wins = 0;
        for task in tasks {
            if task.await.expect("task") {
                wins += 1;
            }
        }
        assert_eq!(wins, 1);
        // Consumed tokens stay consumed.
        let mut conn = pool.acquire().await.expect("conn");
        assert!(matches!(
            consume_token(&mut conn, &token, TokenKind::Enroll).await,
            Err(TokenError::Consumed)
        ));
    }

    #[tokio::test]
    async fn token_expiry_and_wrong_kind() {
        let (pool, _guard) = pool().await;
        let principal = operator(&pool).await;
        let (_id, token) = mint_token(
            &pool,
            TokenKind::Recover,
            Some(&principal),
            &[],
            None,
            -1,
            "",
        )
        .await
        .expect("mint");
        let mut conn = pool.acquire().await.expect("conn");
        assert!(matches!(
            consume_token(&mut conn, &token, TokenKind::Recover).await,
            Err(TokenError::Expired)
        ));
        let (_id, token) = mint_token(
            &pool,
            TokenKind::Enroll,
            Some(&principal),
            &[],
            None,
            ENROLL_TTL_SECS,
            "",
        )
        .await
        .expect("mint");
        assert!(matches!(
            consume_token(&mut conn, &token, TokenKind::Recover).await,
            Err(TokenError::WrongKind)
        ));
    }

    #[tokio::test]
    async fn session_idle_and_absolute_expiry() {
        let (pool, _guard) = pool().await;
        let principal = operator(&pool).await;
        let (session_id, token) = create_session(&pool, &principal).await.expect("session");
        assert!(load_session(&pool, &token).await.expect("load").is_some());
        // Backdate last_seen past the idle window: gone.
        let idle = (chrono::Utc::now() - chrono::Duration::seconds(SESSION_IDLE_SECS + 60))
            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
        sqlx::query("UPDATE auth_session SET last_seen_at = ? WHERE id = ?")
            .bind(&idle)
            .bind(&session_id)
            .execute(&pool)
            .await
            .expect("backdate");
        assert!(load_session(&pool, &token).await.expect("load").is_none());
        // Fresh session, backdated creation past the absolute window: gone.
        let (session_id, token) = create_session(&pool, &principal).await.expect("session");
        let old = (chrono::Utc::now() - chrono::Duration::seconds(SESSION_ABSOLUTE_SECS + 60))
            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
        sqlx::query("UPDATE auth_session SET created_at = ?, last_seen_at = ? WHERE id = ?")
            .bind(&old)
            .bind(now_iso())
            .bind(&session_id)
            .execute(&pool)
            .await
            .expect("backdate");
        assert!(load_session(&pool, &token).await.expect("load").is_none());
    }

    /// Disabling revokes sessions *and* bearer grants in the same
    /// transaction and audits the counts; entitlements stay, so the
    /// record of what the principal holds survives the kill.
    #[tokio::test]
    async fn disable_revokes_bearer_grants_but_keeps_entitlements() {
        use super::super::grants::{
            create_entitlement, entitlements_for_principal, NewEntitlement,
        };
        use super::super::{create_grant, NewGrant, Resource, Scope};
        let (pool, _guard) = pool().await;
        let principal = operator(&pool).await;
        create_entitlement(
            &pool,
            &NewEntitlement {
                principal_id: principal.clone(),
                label: "standing".to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
            },
        )
        .await
        .expect("entitlement");
        let (_, bearer) = create_grant(
            &pool,
            &NewGrant {
                principal_id: principal.clone(),
                label: "token".to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        let mut conn = pool.acquire().await.expect("conn");
        assert!(disable_principal(&mut conn, "test", &principal)
            .await
            .expect("disable"));
        conn.close().await.expect("close");
        assert!(super::super::authenticate(&pool, &bearer)
            .await
            .expect("auth")
            .is_none());
        assert_eq!(
            entitlements_for_principal(&pool, &principal)
                .await
                .expect("db")
                .len(),
            1
        );
        let outcome: String = sqlx::query_scalar(
            "SELECT outcome FROM audit_log WHERE action = 'principal.disable' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .expect("audit");
        assert!(outcome.contains("revoked_grants=1"), "{outcome}");
        assert!(outcome.contains("revoked_sessions=0"), "{outcome}");
    }

    #[tokio::test]
    async fn disable_revokes_sessions() {
        let (pool, _guard) = pool().await;
        let principal = operator(&pool).await;
        let (_id, token) = create_session(&pool, &principal).await.expect("session");
        let mut conn = pool.acquire().await.expect("conn");
        assert!(disable_principal(&mut conn, "test", &principal)
            .await
            .expect("disable"));
        conn.close().await.expect("close");
        assert!(load_session(&pool, &token).await.expect("load").is_none());
    }

    #[tokio::test]
    async fn challenge_single_use_and_concurrent_consume() {
        let (pool, _guard) = pool().await;
        let principal = operator(&pool).await;
        let (id, _challenge) = create_challenge(
            &pool,
            ChallengeKind::Register,
            Some(&principal),
            None,
            "noite.now",
            "https://api.noite.now",
        )
        .await
        .expect("challenge");
        let mut tasks = Vec::new();
        for _ in 0..10 {
            let pool = pool.clone();
            let id = id.clone();
            tasks.push(tokio::spawn(async move {
                let mut conn = pool.acquire().await.expect("conn");
                consume_challenge(&mut conn, &id).await.is_ok()
            }));
        }
        let mut wins = 0;
        for task in tasks {
            if task.await.expect("task") {
                wins += 1;
            }
        }
        assert_eq!(wins, 1);
    }
}
