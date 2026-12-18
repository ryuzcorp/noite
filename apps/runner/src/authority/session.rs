//! Runner sessions for human operator principals (stack spec §4.4).
//!
//! Humans authenticate through Noite ID; after the hand-off the runner
//! issues the existing `__Host-noite_session` cookie. A session authorizes
//! `/auth` and `/oauth` only — never `/api/v1` API calls, which stay
//! bearer-only and CSRF-free.

use sqlx::{SqliteConnection, SqlitePool};

use super::{bearer_digest, write_audit, AuditEntry, GrantMeta};
use crate::models::{new_id, now_iso};

/// Idle expiry: 12 h without a session-authorized request.
pub const SESSION_IDLE_SECS: i64 = 12 * 3600;
/// Absolute expiry: 7 d after creation, no matter the activity.
pub const SESSION_ABSOLUTE_SECS: i64 = 7 * 86400;

/// The session cookie name. `__Host-` requires Secure + Path=/ + no Domain,
/// which the setter in `api::farol_auth` always sends together.
pub const SESSION_COOKIE: &str = "__Host-noite_session";

fn mint_session_token() -> String {
    let bytes: [u8; 32] = rand::random();
    let mut out = String::with_capacity(67);
    out.push_str("ns_");
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

type SessionLookupRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    i64,
);

/// A valid session as the session middleware sees it.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub principal_id: String,
    pub principal_kind: String,
    pub principal_display: String,
    /// Last passkey assertion time (Unix milliseconds) carried from the
    /// Noite ID hand-off.
    pub auth_time: i64,
}

/// A principal's standing, for the consent page.
#[derive(Debug, Clone)]
pub struct PrincipalInfo {
    #[allow(dead_code)]
    pub id: String,
    pub disabled: bool,
}

/// Open a session for a live operator principal. Returns the session id
/// plus the cookie value — the only moment the value exists outside the
/// caller's hands. Takes any executor so hand-off redemption commits inside
/// the caller's transaction.
pub async fn create_session<'e, E>(
    executor: E,
    principal_id: &str,
    auth_time: i64,
) -> Result<(String, String), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let id = new_id();
    let token = mint_session_token();
    let now = now_iso();
    sqlx::query(
        "INSERT INTO auth_session \
         (id, principal_id, token_digest, created_at, last_seen_at, auth_time) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(principal_id)
    .bind(bearer_digest(&token))
    .bind(&now)
    .bind(&now)
    .bind(auth_time)
    .execute(executor)
    .await?;
    Ok((id, token))
}

/// Resolve a session cookie value. `None` covers unknown, revoked,
/// idle-expired, absolute-expired, disabled-principal and disabled or
/// missing Noite ID link sessions alike — a session failure is never
/// distinguished from a missing one. A valid hit touches `last_seen_at`
/// (idle is activity-relative, not creation-relative).
pub async fn load_session(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<SessionInfo>, sqlx::Error> {
    let digest = bearer_digest(token.trim());
    let row: Option<SessionLookupRow> =
        sqlx::query_as(
            "SELECT s.id, s.principal_id, s.created_at, s.last_seen_at, p.kind, p.display, p.disabled_at, s.auth_time \
             FROM auth_session s \
             JOIN principal p ON p.id = s.principal_id \
             JOIN principal_identity pi ON pi.principal_id = s.principal_id \
             JOIN identity_user u ON u.id = pi.identity_user_id \
             WHERE s.token_digest = ? AND s.revoked_at IS NULL \
               AND p.kind = 'operator' AND p.disabled_at IS NULL AND u.disabled_at IS NULL",
        )
        .bind(&digest)
        .fetch_optional(pool)
        .await?;
    let Some((
        session_id,
        principal_id,
        created_at,
        last_seen_at,
        kind,
        display,
        disabled_at,
        auth_time,
    )) = row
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
        auth_time,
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

/// Revoke every live session of a principal (disable, recovery). Returns the
/// revoked count for the audit trail.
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
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT id, disabled_at FROM principal WHERE id = ?")
            .bind(principal_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(id, disabled_at)| PrincipalInfo {
        id,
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
    let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM principal WHERE id = ?")
        .bind(principal_id)
        .fetch_optional(&mut *conn)
        .await?;
    let revoked_sessions = revoke_principal_sessions(&mut *conn, principal_id).await?;
    let revoked_grants = if kind.as_deref() == Some("operator") {
        super::operator::revoke_linked_human_grants(&mut *conn, principal_id).await?
    } else {
        super::grants::revoke_principal_grants(&mut *conn, principal_id).await?
    };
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
/// the consent page intersects the OAuth request against these.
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
        crate::authority::operator::link_test_identity(pool, &id).await;
        id
    }

    #[tokio::test]
    async fn session_idle_and_absolute_expiry() {
        let (pool, _guard) = pool().await;
        let principal = operator(&pool).await;
        let (session_id, token) =
            create_session(&pool, &principal, chrono::Utc::now().timestamp_millis())
                .await
                .expect("session");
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
        let (session_id, token) =
            create_session(&pool, &principal, chrono::Utc::now().timestamp_millis())
                .await
                .expect("session");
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

    #[tokio::test]
    async fn disable_revokes_bearer_grants_but_keeps_entitlements() {
        use super::super::grants::{
            create_entitlement, entitlements_for_principal, NewEntitlement,
        };
        use super::super::{create_grant, create_grant_with_origin, NewGrant, Resource, Scope};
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
        let (_, bearer) = create_grant_with_origin(
            &pool,
            &NewGrant {
                principal_id: principal.clone(),
                label: "token".to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
                expires_at: None,
            },
            "oauth",
        )
        .await
        .expect("grant");
        let (manual_meta, _manual_bearer) = create_grant(
            &pool,
            &NewGrant {
                principal_id: principal.clone(),
                label: "manual".to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("manual grant");
        let mut conn = pool.acquire().await.expect("conn");
        assert!(disable_principal(&mut conn, "test", &principal)
            .await
            .expect("disable"));
        conn.close().await.expect("close");
        assert!(super::super::authenticate(&pool, &bearer)
            .await
            .expect("auth")
            .is_none());
        let manual_revoked: Option<String> =
            sqlx::query_scalar("SELECT revoked_at FROM grant WHERE id = ?")
                .bind(&manual_meta.id)
                .fetch_one(&pool)
                .await
                .expect("manual grant row");
        assert!(
            manual_revoked.is_none(),
            "manual grant must survive principal disable"
        );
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
        let (_id, token) = create_session(&pool, &principal, chrono::Utc::now().timestamp_millis())
            .await
            .expect("session");
        let mut conn = pool.acquire().await.expect("conn");
        assert!(disable_principal(&mut conn, "test", &principal)
            .await
            .expect("disable"));
        conn.close().await.expect("close");
        assert!(load_session(&pool, &token).await.expect("load").is_none());
    }
}
