//! Edge identity contract consumed by the IdentityEdge slice (Void platform
//! zero-trust on protected project hosts).
//!
//! The flow: `/edge/authorize` authenticates the visitor on `id.<base>` and
//! mints a single-use code bound to `(project_id, host)`; the edge redeems it
//! with [`redeem_code`], checks the project's allowed groups, opens a
//! host-bound session with [`create_session`], and resolves it on every
//! request with [`resolve_session`]. Bytes are opaque tokens; only SHA-256
//! digests are stored. `host` is the lowercase project hostname without port
//! (both sides normalize defensively with [`normalize_binding_host`]).

#![allow(dead_code)] // consumed by the IdentityEdge slice; used in tests here

use sqlx::SqlitePool;

use crate::models::now_iso;

use super::store::{
    digest, insert_edge_code, insert_edge_session, random_token, user_group_names,
    EDGE_SESSION_IDLE_SECS,
};

/// The identity the edge injects as `Void-Access-*` headers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EdgeIdentity {
    pub user_id: String,
    pub sub: String,
    pub email: String,
    pub email_verified: bool,
    pub name: String,
    pub groups: Vec<String>,
}

/// Normalize the host binding value (lowercase, port and trailing dot
/// stripped). Exposed so the edge slice can use the exact same rule.
pub fn normalize_host(host: &str) -> String {
    super::store::normalize_binding_host(host)
}

/// Mint a single-use edge authorization code (60 s TTL), bound to the user,
/// project and host. `/edge/authorize` calls this after authenticating the
/// visitor; the raw value travels only in the callback query.
pub async fn mint_edge_code(
    pool: &SqlitePool,
    user_id: &str,
    project_id: &str,
    host: &str,
) -> Result<String, sqlx::Error> {
    let host = normalize_host(host);
    let code = random_token("nie_");
    insert_edge_code(pool, &digest(&code), user_id, project_id, &host).await?;
    Ok(code)
}

/// Redeem a one-time edge code for `(project_id, host)`. Single use, 60 s
/// expiry, and bound to the exact project + host: any mismatch, replay,
/// expiry, unknown code, or disabled/deleted user returns `None`.
pub async fn redeem_code(
    pool: &SqlitePool,
    code: &str,
    project_id: &str,
    host: &str,
) -> Result<Option<EdgeIdentity>, sqlx::Error> {
    if code.is_empty() || code.len() > 256 || project_id.is_empty() {
        return Ok(None);
    }
    let host = normalize_host(host);
    if host.is_empty() {
        return Ok(None);
    }
    let now = now_iso();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let claimed: Option<(String,)> = sqlx::query_as(
        "UPDATE identity_edge_code SET consumed_at = ? \
         WHERE code_digest = ? AND project_id = ? AND host = ? \
           AND consumed_at IS NULL AND expires_at > ? \
         RETURNING user_id",
    )
    .bind(&now)
    .bind(digest(code))
    .bind(project_id)
    .bind(&host)
    .bind(&now)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((user_id,)) = claimed else {
        tx.commit().await?;
        return Ok(None);
    };
    let user: Option<(String, i64, String, String, Option<String>)> = sqlx::query_as(
        "SELECT email, email_verified, name, username, disabled_at FROM identity_user WHERE id = ?",
    )
    .bind(&user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((email, email_verified, name, username, disabled_at)) = user else {
        tx.commit().await?;
        return Ok(None);
    };
    if disabled_at.is_some() {
        tx.commit().await?;
        return Ok(None);
    }
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT g.name FROM identity_group g JOIN identity_group_member m ON m.group_id = g.id \
         WHERE m.user_id = ? ORDER BY g.name",
    )
    .bind(&user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let groups: Vec<String> = rows.into_iter().map(|r| r.0).collect();
    let name = if name.is_empty() { username } else { name };
    let verified = email_verified != 0;
    Ok(Some(EdgeIdentity {
        sub: user_id.clone(),
        user_id,
        email: if verified { email } else { String::new() },
        email_verified: verified,
        name,
        groups,
    }))
}

/// Open an edge visitor session bound to `(project_id, host)`. Returns the
/// cookie value (`__Host-noite_access`); only its digest is stored. Sliding
/// 24 h idle, 30 d absolute.
pub async fn create_session(
    pool: &SqlitePool,
    project_id: &str,
    host: &str,
    user_id: &str,
) -> Result<String, sqlx::Error> {
    let host = normalize_host(host);
    let token = random_token("nss_");
    insert_edge_session(pool, &digest(&token), user_id, project_id, &host).await?;
    Ok(token)
}

/// Resolve an edge session cookie on `(project_id, host)`: exact binding,
/// unrevoked, unexpired (sliding idle + absolute), and the user still
/// active. A valid hit slides the idle window. Any failure reads as `None`.
pub async fn resolve_session(
    pool: &SqlitePool,
    token: &str,
    project_id: &str,
    host: &str,
) -> Result<Option<EdgeIdentity>, sqlx::Error> {
    if token.is_empty() || token.len() > 256 || project_id.is_empty() {
        return Ok(None);
    }
    let host = normalize_host(host);
    if host.is_empty() {
        return Ok(None);
    }
    type Row = (
        String,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        String,
        i64,
        String,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT s.id, s.user_id, s.project_id, s.host, s.last_seen_at, s.idle_expires_at, \
                s.revoked_at, u.email, u.email_verified, u.name, u.disabled_at \
         FROM identity_edge_session s JOIN identity_user u ON u.id = s.user_id \
         WHERE s.token_digest = ?",
    )
    .bind(digest(token))
    .fetch_optional(pool)
    .await?;
    let Some((
        session_id,
        user_id,
        stored_project,
        stored_host,
        last_seen_at,
        idle_expires_at,
        revoked_at,
        email,
        email_verified,
        name,
        disabled_at,
    )) = row
    else {
        return Ok(None);
    };
    if revoked_at.is_some() || disabled_at.is_some() {
        return Ok(None);
    }
    if stored_project != project_id || stored_host != host {
        return Ok(None);
    }
    let now = chrono::Utc::now();
    let now_str = now_iso();
    if idle_expires_at <= now_str {
        return Ok(None);
    }
    // Absolute expiry is re-checked against the stored row in SQL below via
    // the same time string format; select it separately to keep the tuple
    // small.
    let absolute: Option<(String,)> =
        sqlx::query_as("SELECT absolute_expires_at FROM identity_edge_session WHERE id = ?")
            .bind(&session_id)
            .fetch_optional(pool)
            .await?;
    if let Some((absolute_expires_at,)) = absolute {
        if absolute_expires_at <= now_str {
            return Ok(None);
        }
    } else {
        return Ok(None);
    }
    // Slide the idle window at most once a minute per session; a page with
    // many subrequests resolves the cookie repeatedly and must not write
    // SQLite on every one.
    let stale = chrono::DateTime::parse_from_rfc3339(&last_seen_at)
        .map(|seen| seen.with_timezone(&chrono::Utc) <= now - chrono::Duration::minutes(1))
        .unwrap_or(true);
    if stale {
        let new_idle = (now + chrono::Duration::seconds(EDGE_SESSION_IDLE_SECS))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query(
            "UPDATE identity_edge_session SET last_seen_at = ?, idle_expires_at = ? WHERE id = ?",
        )
        .bind(&now_str)
        .bind(&new_idle)
        .bind(&session_id)
        .execute(pool)
        .await?;
    }
    let groups = user_group_names(pool, &user_id).await?;
    let verified = email_verified != 0;
    Ok(Some(EdgeIdentity {
        sub: user_id.clone(),
        user_id,
        email: if verified { email } else { String::new() },
        email_verified: verified,
        name,
        groups,
    }))
}

/// Revoke one edge session (logout on the protected host). Idempotent.
pub async fn revoke_session(pool: &SqlitePool, token: &str) -> Result<(), sqlx::Error> {
    if token.is_empty() || token.len() > 256 {
        return Ok(());
    }
    let now = now_iso();
    sqlx::query(
        "UPDATE identity_edge_session SET revoked_at = COALESCE(revoked_at, ?) WHERE token_digest = ?",
    )
    .bind(&now)
    .bind(digest(token))
    .execute(pool)
    .await?;
    Ok(())
}

/// Group names of one active user, sorted (the edge checks a project's
/// allowed groups against this).
#[allow(dead_code)]
pub async fn user_groups(pool: &SqlitePool, user_id: &str) -> Result<Vec<String>, sqlx::Error> {
    user_group_names(pool, user_id).await
}
