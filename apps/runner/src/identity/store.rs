//! Noite ID durable store: end-user directory, passkeys, groups, sessions,
//! clients, consents, authorization codes, refresh families, signing keys,
//! invitations, email codes, and the edge hand-off tables.
//!
//! Only digests of bearer values are stored (same SHA-256 discipline as the
//! operator authority). Every multi-step claim uses one conditional UPDATE /
//! `BEGIN IMMEDIATE` transaction so single-use stays single-use under races.

use chrono::{Duration, Utc};
use sqlx::{SqliteConnection, SqlitePool};

use crate::authority::bearer_digest;
use crate::models::now_iso;

use base64::Engine as _;

pub const SESSION_COOKIE: &str = "__Host-noite_id_session";
pub const AUTH_PASSKEY: &str = "passkey";
pub const AUTH_EMAIL_CODE: &str = "email_code";
pub const SESSION_IDLE_SECS: i64 = 7 * 86400;
pub const SESSION_ABSOLUTE_SECS: i64 = 30 * 86400;
pub const CHALLENGE_TTL_SECS: i64 = 300;
pub const INVITATION_TTL_SECS: i64 = 7 * 86400;
pub const AUTH_CODE_TTL_SECS: i64 = 600;
pub const ACCESS_TOKEN_TTL_SECS: i64 = 3600;
pub const REFRESH_TOKEN_TTL_SECS: i64 = 30 * 86400;
pub const ID_TOKEN_TTL_SECS: i64 = 3600;
pub const EMAIL_CODE_TTL_SECS: i64 = 600;
/// Five misses on one code (or per user within the window) burn the code and
/// lock email verification for that user for 15 minutes.
pub const EMAIL_CODE_MAX_FAILURES: i64 = 5;
pub const EMAIL_USER_FAIL_WINDOW_SECS: i64 = 15 * 60;
pub const EDGE_CODE_TTL_SECS: i64 = 60;
#[allow(dead_code)]
pub const EDGE_SESSION_IDLE_SECS: i64 = 24 * 3600;
#[allow(dead_code)]
pub const EDGE_SESSION_ABSOLUTE_SECS: i64 = 30 * 86400;

pub const SCOPE_OPENID: &str = "openid";
pub const SCOPE_PROFILE: &str = "profile";
pub const SCOPE_EMAIL: &str = "email";
pub const SCOPE_GROUPS: &str = "groups";
pub const KNOWN_SCOPES: &[&str] = &[SCOPE_OPENID, SCOPE_PROFILE, SCOPE_EMAIL, SCOPE_GROUPS];

/// Opaque bearer with a recognizable prefix; 256 random bits.
pub(crate) fn random_token(prefix: &str) -> String {
    let bytes: [u8; 32] = rand::random();
    format!(
        "{prefix}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

pub(crate) fn digest(token: &str) -> String {
    bearer_digest(token)
}

pub(crate) fn expiry_in(secs: i64) -> String {
    (Utc::now() + Duration::seconds(secs)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Normalize a binding host: lowercase, trailing dot stripped, port stripped.
pub fn normalize_binding_host(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_port = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        trimmed.split(':').next().unwrap_or(trimmed)
    };
    without_port.trim_end_matches('.').to_ascii_lowercase()
}

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: String,
    pub email: String,
    pub email_verified: bool,
    pub username: String,
    pub name: String,
    pub disabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl User {
    /// `preferred_username` claim: explicit username, else email local part,
    /// else the opaque subject id.
    pub fn preferred_username(&self) -> String {
        if !self.username.is_empty() {
            return self.username.clone();
        }
        if let Some((local, _)) = self.email.split_once('@') {
            if !local.is_empty() {
                return local.to_string();
            }
        }
        self.id.clone()
    }
}

type UserRow = (
    String,
    String,
    i64,
    String,
    String,
    Option<String>,
    String,
    String,
);

fn user_from_row(row: UserRow) -> User {
    User {
        id: row.0,
        email: row.1,
        email_verified: row.2 != 0,
        username: row.3,
        name: row.4,
        disabled: row.5.is_some(),
        created_at: row.6,
        updated_at: row.7,
    }
}

const USER_COLS: &str =
    "id, email, email_verified, username, name, disabled_at, created_at, updated_at";

pub async fn list_users(pool: &SqlitePool) -> Result<Vec<User>, sqlx::Error> {
    let sql = format!("SELECT {USER_COLS} FROM identity_user ORDER BY created_at, id");
    let rows: Vec<UserRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(user_from_row).collect())
}

pub async fn get_user(pool: &SqlitePool, id: &str) -> Result<Option<User>, sqlx::Error> {
    let sql = format!("SELECT {USER_COLS} FROM identity_user WHERE id = ?");
    let row: Option<UserRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(user_from_row))
}

pub async fn get_user_conn(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<Option<User>, sqlx::Error> {
    let sql = format!("SELECT {USER_COLS} FROM identity_user WHERE id = ?");
    let row: Option<UserRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.map(user_from_row))
}

pub async fn get_user_by_email(
    pool: &SqlitePool,
    email: &str,
) -> Result<Option<User>, sqlx::Error> {
    let email = email.trim().to_ascii_lowercase();
    if email.is_empty() {
        return Ok(None);
    }
    let sql = format!("SELECT {USER_COLS} FROM identity_user WHERE lower(email) = ?");
    let row: Option<UserRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(email)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(user_from_row))
}

pub async fn insert_user<'e, E>(
    executor: E,
    id: &str,
    email: &str,
    email_verified: bool,
    username: &str,
    name: &str,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_user (id, email, email_verified, username, name, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(email.trim())
    .bind(i64::from(email_verified))
    .bind(username.trim())
    .bind(name.trim())
    .bind(&now)
    .bind(&now)
    .execute(executor)
    .await?;
    Ok(())
}

pub async fn create_user(
    pool: &SqlitePool,
    email: &str,
    email_verified: bool,
    username: &str,
    name: &str,
) -> Result<User, sqlx::Error> {
    let id = crate::models::new_id();
    insert_user(pool, &id, email, email_verified, username, name).await?;
    Ok(get_user(pool, &id).await?.expect("freshly created user"))
}

#[derive(Debug, Clone, Default)]
pub struct UserPatch {
    pub email: Option<String>,
    pub email_verified: Option<bool>,
    pub username: Option<String>,
    pub name: Option<String>,
}

pub async fn update_user(
    pool: &SqlitePool,
    id: &str,
    patch: &UserPatch,
) -> Result<Option<User>, sqlx::Error> {
    let Some(mut user) = get_user(pool, id).await? else {
        return Ok(None);
    };
    if let Some(email) = &patch.email {
        user.email = email.trim().to_string();
    }
    if let Some(verified) = patch.email_verified {
        user.email_verified = verified;
    }
    if let Some(username) = &patch.username {
        user.username = username.trim().to_string();
    }
    if let Some(name) = &patch.name {
        user.name = name.trim().to_string();
    }
    let now = now_iso();
    sqlx::query(
        "UPDATE identity_user SET email = ?, email_verified = ?, username = ?, name = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&user.email)
    .bind(i64::from(user.email_verified))
    .bind(&user.username)
    .bind(&user.name)
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    user.updated_at = now;
    Ok(Some(user))
}

/// Disable a user: revoke every identity session, access token, refresh
/// token and edge session synchronously. Returns whether the row existed.
pub async fn disable_user(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let now = now_iso();
    let res = sqlx::query("UPDATE identity_user SET disabled_at = COALESCE(disabled_at, ?), updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if res.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE identity_session SET revoked_at = COALESCE(revoked_at, ?) WHERE user_id = ?",
    )
    .bind(&now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE identity_access_token SET revoked_at = COALESCE(revoked_at, ?) WHERE user_id = ?",
    )
    .bind(&now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE identity_refresh_token SET revoked_at = COALESCE(revoked_at, ?) WHERE user_id = ?",
    )
    .bind(&now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE identity_edge_session SET revoked_at = COALESCE(revoked_at, ?) WHERE user_id = ?",
    )
    .bind(&now)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let linked: Option<(String,)> =
        sqlx::query_as("SELECT principal_id FROM principal_identity WHERE identity_user_id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some((principal_id,)) = linked {
        crate::authority::operator::revoke_linked_human_access(&mut tx, &principal_id).await?;
    }
    tx.commit().await?;
    Ok(true)
}

pub async fn enable_user(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let now = now_iso();
    let res =
        sqlx::query("UPDATE identity_user SET disabled_at = NULL, updated_at = ? WHERE id = ?")
            .bind(&now)
            .bind(id)
            .execute(pool)
            .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn delete_user(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let linked: Option<(String,)> =
        sqlx::query_as("SELECT principal_id FROM principal_identity WHERE identity_user_id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some((principal_id,)) = linked {
        crate::authority::operator::revoke_linked_human_access(&mut tx, &principal_id).await?;
    }
    let res = sqlx::query("DELETE FROM identity_user WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(res.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Passkeys
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PasskeySummary {
    pub cred_id: String,
    pub alg: i32,
    pub label: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

pub struct CredentialAuth {
    pub user_id: String,
    pub alg: i32,
    pub cose_key: Vec<u8>,
    pub disabled: bool,
}

pub async fn credential_for_auth(
    pool: &SqlitePool,
    cred_id: &str,
) -> Result<Option<CredentialAuth>, sqlx::Error> {
    let row: Option<(String, i32, Vec<u8>, Option<String>)> = sqlx::query_as(
        "SELECT p.user_id, p.alg, p.cose_key, u.disabled_at \
         FROM identity_passkey p JOIN identity_user u ON u.id = p.user_id \
         WHERE p.cred_id = ?",
    )
    .bind(cred_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| CredentialAuth {
        user_id: r.0,
        alg: r.1,
        cose_key: r.2,
        disabled: r.3.is_some(),
    }))
}

#[allow(clippy::too_many_arguments)]
pub async fn register_passkey(
    conn: &mut SqliteConnection,
    user_id: &str,
    cred_id: &str,
    alg: i32,
    cose_key: &[u8],
    sign_count: u32,
    transports: &str,
    aaguid: &str,
    label: &str,
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_passkey (cred_id, user_id, alg, cose_key, sign_count, transports, aaguid, label, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(cred_id)
    .bind(user_id)
    .bind(alg)
    .bind(cose_key)
    .bind(sign_count as i64)
    .bind(transports)
    .bind(aaguid)
    .bind(label)
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn record_assertion(
    conn: &mut SqliteConnection,
    cred_id: &str,
    sign_count: u32,
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    sqlx::query("UPDATE identity_passkey SET sign_count = ?, last_used_at = ? WHERE cred_id = ?")
        .bind(sign_count as i64)
        .bind(&now)
        .bind(cred_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn list_passkeys(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<PasskeySummary>, sqlx::Error> {
    let rows: Vec<(String, i32, String, String, Option<String>)> = sqlx::query_as(
        "SELECT cred_id, alg, label, created_at, last_used_at \
         FROM identity_passkey WHERE user_id = ? ORDER BY created_at, cred_id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| PasskeySummary {
            cred_id: r.0,
            alg: r.1,
            label: r.2,
            created_at: r.3,
            last_used_at: r.4,
        })
        .collect())
}
pub async fn remove_passkey(
    pool: &SqlitePool,
    user_id: &str,
    cred_id: &str,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM identity_passkey WHERE user_id = ? AND cred_id = ?")
        .bind(user_id)
        .bind(cred_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Groups
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Group {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub member_count: i64,
}

pub async fn list_groups(pool: &SqlitePool) -> Result<Vec<Group>, sqlx::Error> {
    let rows: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT g.id, g.name, g.created_at, (SELECT COUNT(*) FROM identity_group_member m WHERE m.group_id = g.id) \
         FROM identity_group g ORDER BY g.name, g.id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Group {
            id: r.0,
            name: r.1,
            created_at: r.2,
            member_count: r.3,
        })
        .collect())
}

pub async fn get_group(pool: &SqlitePool, id: &str) -> Result<Option<Group>, sqlx::Error> {
    let row: Option<(String, String, String, i64)> = sqlx::query_as(
        "SELECT g.id, g.name, g.created_at, (SELECT COUNT(*) FROM identity_group_member m WHERE m.group_id = g.id) \
         FROM identity_group g WHERE g.id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| Group {
        id: r.0,
        name: r.1,
        created_at: r.2,
        member_count: r.3,
    }))
}

pub async fn create_group(pool: &SqlitePool, name: &str) -> Result<Group, sqlx::Error> {
    let id = crate::models::new_id();
    let now = now_iso();
    sqlx::query("INSERT INTO identity_group (id, name, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(name.trim())
        .bind(&now)
        .execute(pool)
        .await?;
    Ok(Group {
        id,
        name: name.trim().to_string(),
        created_at: now,
        member_count: 0,
    })
}

pub async fn rename_group(
    pool: &SqlitePool,
    id: &str,
    name: &str,
) -> Result<Option<Group>, sqlx::Error> {
    let res = sqlx::query("UPDATE identity_group SET name = ? WHERE id = ?")
        .bind(name.trim())
        .bind(id)
        .execute(pool)
        .await?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    get_group(pool, id).await
}

pub async fn delete_group(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM identity_group WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn add_group_member(
    pool: &SqlitePool,
    group_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "INSERT OR IGNORE INTO identity_group_member (group_id, user_id, created_at) VALUES (?, ?, ?)",
    )
    .bind(group_id)
    .bind(user_id)
    .bind(now_iso())
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn remove_group_member(
    pool: &SqlitePool,
    group_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM identity_group_member WHERE group_id = ? AND user_id = ?")
        .bind(group_id)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn user_group_ids(pool: &SqlitePool, user_id: &str) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT group_id FROM identity_group_member WHERE user_id = ? ORDER BY group_id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// Group names of one user, sorted — the `groups` claim and edge identity.
pub async fn user_group_names(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT g.name FROM identity_group g JOIN identity_group_member m ON m.group_id = g.id \
         WHERE m.user_id = ? ORDER BY g.name",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

pub async fn user_group_ids_conn(
    conn: &mut SqliteConnection,
    user_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT group_id FROM identity_group_member WHERE user_id = ? ORDER BY group_id",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

pub async fn user_group_names_conn(
    conn: &mut SqliteConnection,
    user_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT g.name FROM identity_group g JOIN identity_group_member m ON m.group_id = g.id \
         WHERE m.user_id = ? ORDER BY g.name",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

pub async fn client_allows_user_conn(
    conn: &mut SqliteConnection,
    client: &Client,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    if client.open_to_all {
        return Ok(true);
    }
    if client.allowed_groups.is_empty() {
        return Ok(false);
    }
    let groups = user_group_ids_conn(&mut *conn, user_id).await?;
    Ok(client
        .allowed_groups
        .iter()
        .any(|allowed| groups.iter().any(|g| g == allowed)))
}

// ---------------------------------------------------------------------------
// Email sign-in codes
// ---------------------------------------------------------------------------

pub async fn issue_email_code(pool: &SqlitePool, user_id: &str) -> Result<String, sqlx::Error> {
    // Six digits from CSPRNG; `rand::random::<u32>() % 1_000_000` is uniform
    // enough for a 10-minute, rate-policed recovery code.
    let value = format!("{:06}", rand::random::<u32>() % 1_000_000);
    let id = crate::models::new_id();
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_email_code (id, user_id, code_digest, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(digest(&format!("{id}:{value}")))
    .bind(&now)
    .bind(expiry_in(EMAIL_CODE_TTL_SECS))
    .execute(pool)
    .await?;
    Ok(value)
}

async fn record_email_user_failure(
    conn: &mut SqliteConnection,
    user_id: &str,
    now: &str,
) -> Result<(), sqlx::Error> {
    let cutoff = (Utc::now() - Duration::seconds(EMAIL_USER_FAIL_WINDOW_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let row: Option<(i64, String)> = sqlx::query_as(
        "SELECT failed_attempts, window_started_at FROM identity_email_attempt WHERE user_id = ?",
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let (fresh, prev, started) = match row {
        Some((prev, started)) if started > cutoff => (true, prev, started),
        _ => (false, 0, now.to_string()),
    };
    let next = if fresh { prev + 1 } else { 1 };
    sqlx::query(
        "INSERT INTO identity_email_attempt (user_id, failed_attempts, window_started_at, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(user_id) DO UPDATE SET failed_attempts = excluded.failed_attempts, \
           window_started_at = excluded.window_started_at, updated_at = excluded.updated_at",
    )
    .bind(user_id)
    .bind(next)
    .bind(&started)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    if next >= EMAIL_CODE_MAX_FAILURES {
        sqlx::query(
            "UPDATE identity_email_code SET consumed_at = COALESCE(consumed_at, ?) \
             WHERE user_id = ? AND consumed_at IS NULL",
        )
        .bind(now)
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Verify the newest live code for `user_id` (only the newest is accepted).
/// Wrong guesses increment per-code and per-user counters; five misses burn
/// the code and lock the user's email verification for the failure window.
/// A match consumes the code and resets the user failure window. Runs inside
/// the caller's `BEGIN IMMEDIATE` transaction so failures persist even when
/// the handler returns 401.
pub async fn consume_email_code(
    conn: &mut SqliteConnection,
    user_id: &str,
    code: &str,
) -> Result<bool, sqlx::Error> {
    let now = now_iso();
    let cutoff = (Utc::now() - Duration::seconds(EMAIL_USER_FAIL_WINDOW_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let locked: Option<(i64, String)> = sqlx::query_as(
        "SELECT failed_attempts, window_started_at FROM identity_email_attempt WHERE user_id = ?",
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((failed, started)) = locked {
        if started > cutoff && failed >= EMAIL_CODE_MAX_FAILURES {
            sqlx::query(
                "UPDATE identity_email_code SET consumed_at = COALESCE(consumed_at, ?) \
                 WHERE user_id = ? AND consumed_at IS NULL",
            )
            .bind(&now)
            .bind(user_id)
            .execute(&mut *conn)
            .await?;
            return Ok(false);
        }
    }
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT id, code_digest, failed_attempts FROM identity_email_code \
         WHERE user_id = ? AND consumed_at IS NULL AND expires_at > ? \
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(user_id)
    .bind(&now)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((id, stored, failed_attempts)) = row else {
        return Ok(false);
    };
    if constant_time_eq::constant_time_eq(
        stored.as_bytes(),
        digest(&format!("{id}:{code}")).as_bytes(),
    ) {
        sqlx::query("UPDATE identity_email_code SET consumed_at = ? WHERE id = ?")
            .bind(&now)
            .bind(&id)
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM identity_email_attempt WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut *conn)
            .await?;
        return Ok(true);
    }
    let next_failed = failed_attempts + 1;
    sqlx::query(
        "UPDATE identity_email_code SET failed_attempts = ?, \
         consumed_at = CASE WHEN ? THEN COALESCE(consumed_at, ?) ELSE consumed_at END \
         WHERE id = ?",
    )
    .bind(next_failed)
    .bind(next_failed >= EMAIL_CODE_MAX_FAILURES)
    .bind(&now)
    .bind(&id)
    .execute(&mut *conn)
    .await?;
    record_email_user_failure(&mut *conn, user_id, &now).await?;
    Ok(false)
}

/// Claim an unverified account by verified email ownership (Void takeover):
/// remove every enrolled passkey, every pre-approved OIDC and edge consent,
/// and revoke every identity/access/refresh/edge session, inside the caller's
/// transaction. Runs only on the first email-code verification of an account
/// whose email was still unverified.
pub async fn take_over_unverified_account(
    conn: &mut SqliteConnection,
    user_id: &str,
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    for delete in [
        "DELETE FROM identity_passkey WHERE user_id = ?",
        "DELETE FROM identity_consent WHERE user_id = ?",
        "DELETE FROM identity_edge_consent WHERE user_id = ?",
    ] {
        sqlx::query(delete)
            .bind(user_id)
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
            .bind(user_id)
            .execute(&mut *conn)
            .await?;
    }
    let linked: Option<(String,)> =
        sqlx::query_as("SELECT principal_id FROM principal_identity WHERE identity_user_id = ?")
            .bind(user_id)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some((principal_id,)) = linked {
        crate::authority::operator::revoke_all_principal_access(&mut *conn, &principal_id).await?;
    }
    Ok(())
}

/// Mark a user's stored email as verified (after a code proves possession or
/// an admin invitation names the address). A user with no email stays false.
pub async fn mark_email_verified(
    conn: &mut SqliteConnection,
    user_id: &str,
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    sqlx::query(
        "UPDATE identity_user SET email_verified = 1, updated_at = ? \
         WHERE id = ? AND email <> ''",
    )
    .bind(&now)
    .bind(user_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SessionUser {
    pub session_id: String,
    pub user: User,
    pub auth_method: String,
    /// `identity_session.created_at`: the passkey assertion / email-code
    /// login time that opened this session.
    pub created_at: String,
}

type SessionLookupRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    i64,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    String,
);

pub async fn create_session(
    conn: &mut SqliteConnection,
    user_id: &str,
    auth_method: &str,
) -> Result<(String, String), sqlx::Error> {
    let session_id = crate::models::new_id();
    let token = random_token("nis_");
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_session (id, user_id, token_digest, auth_method, created_at, last_seen_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&session_id)
    .bind(user_id)
    .bind(digest(&token))
    .bind(auth_method)
    .bind(&now)
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    Ok((session_id, token))
}

pub async fn load_session(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<SessionUser>, sqlx::Error> {
    if token.is_empty() || token.len() > 256 {
        return Ok(None);
    }
    let row: Option<SessionLookupRow> = sqlx::query_as(
        "SELECT s.id, s.user_id, s.created_at, s.last_seen_at, s.revoked_at, \
                u.email_verified, u.email, u.username, u.disabled_at, u.name, u.updated_at, s.auth_method, \
                u.created_at \
         FROM identity_session s JOIN identity_user u ON u.id = s.user_id \
         WHERE s.token_digest = ?",
    )
    .bind(digest(token))
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let (
        session_id,
        user_id,
        created_at,
        last_seen_at,
        revoked_at,
        verified,
        email,
        username,
        disabled_at,
        name,
        updated_at,
        auth_method,
        user_created_at,
    ) = row;
    if revoked_at.is_some() || disabled_at.is_some() {
        return Ok(None);
    }
    let now = Utc::now();
    let absolute_ok = crate::models::parse_time(&created_at)
        .map(|t| now <= t + Duration::seconds(SESSION_ABSOLUTE_SECS))
        .unwrap_or(false);
    let idle_ok = crate::models::parse_time(&last_seen_at)
        .map(|t| now <= t + Duration::seconds(SESSION_IDLE_SECS))
        .unwrap_or(false);
    if !absolute_ok || !idle_ok {
        return Ok(None);
    }
    let now_str = now_iso();
    sqlx::query("UPDATE identity_session SET last_seen_at = ? WHERE id = ?")
        .bind(&now_str)
        .bind(&session_id)
        .execute(pool)
        .await?;
    Ok(Some(SessionUser {
        session_id,
        auth_method,
        created_at,
        user: User {
            id: user_id,
            email,
            email_verified: verified != 0,
            username,
            name,
            disabled: false,
            created_at: user_created_at,
            updated_at,
        },
    }))
}

pub async fn revoke_session(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    sqlx::query("UPDATE identity_session SET revoked_at = COALESCE(revoked_at, ?) WHERE id = ?")
        .bind(&now)
        .bind(session_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// WebAuthn challenges
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengeKind {
    Register,
    Login,
    AddPasskey,
}

impl ChallengeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Login => "login",
            Self::AddPasskey => "add_passkey",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "register" => Some(Self::Register),
            "login" => Some(Self::Login),
            "add_passkey" => Some(Self::AddPasskey),
            _ => None,
        }
    }
}

pub struct ChallengeView {
    pub kind: ChallengeKind,
    pub user_id: Option<String>,
    pub token_digest: Option<String>,
    pub challenge: Vec<u8>,
    pub rp_id: String,
    pub origin: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ChallengeError {
    #[error("invalid ceremony")]
    Invalid,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

pub async fn create_challenge(
    pool: &SqlitePool,
    kind: ChallengeKind,
    user_id: Option<&str>,
    token_digest: Option<&str>,
    rp_id: &str,
    origin: &str,
) -> Result<(String, String), sqlx::Error> {
    let id = crate::models::new_id();
    let raw: [u8; 32] = rand::random();
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_challenge (id, kind, user_id, token_digest, challenge, rp_id, origin, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(kind.as_str())
    .bind(user_id)
    .bind(token_digest)
    .bind(&challenge)
    .bind(rp_id)
    .bind(origin)
    .bind(&now)
    .bind(expiry_in(CHALLENGE_TTL_SECS))
    .execute(pool)
    .await?;
    Ok((id, challenge))
}

pub async fn peek_challenge(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(ChallengeKind, Option<String>)>, sqlx::Error> {
    let now = now_iso();
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT kind, user_id FROM identity_challenge WHERE id = ? AND consumed_at IS NULL AND expires_at > ?",
    )
    .bind(id)
    .bind(&now)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(k, u)| ChallengeKind::parse(&k).map(|kind| (kind, u))))
}

/// Atomically claim a challenge. A replay reads as `Invalid`.
pub async fn consume_challenge(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<ChallengeView, ChallengeError> {
    let now = now_iso();
    type ChallengeRow = (
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        String,
    );
    let row: Option<ChallengeRow> = sqlx::query_as(
        "UPDATE identity_challenge SET consumed_at = ? \
             WHERE id = ? AND consumed_at IS NULL AND expires_at > ? \
             RETURNING kind, user_id, token_digest, challenge, rp_id, origin",
    )
    .bind(&now)
    .bind(id)
    .bind(&now)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((kind, user_id, token_digest, challenge, rp_id, origin)) = row else {
        return Err(ChallengeError::Invalid);
    };
    let Some(kind) = ChallengeKind::parse(&kind) else {
        return Err(ChallengeError::Invalid);
    };
    let challenge_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(challenge.as_bytes())
        .map_err(|_| ChallengeError::Invalid)?;
    Ok(ChallengeView {
        kind,
        user_id,
        token_digest,
        challenge: challenge_bytes,
        rp_id,
        origin,
    })
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

pub async fn signup_open(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT value FROM identity_setting WHERE key = 'signup_open'")
            .fetch_optional(pool)
            .await?;
    Ok(row.is_some_and(|r| r.0 == "1" || r.0 == "true"))
}

pub async fn set_signup_open(conn: &mut SqliteConnection, open: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO identity_setting (key, value) VALUES ('signup_open', ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(if open { "1" } else { "0" })
    .execute(&mut *conn)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Invitations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Invitation {
    pub id: String,
    pub email: String,
    pub name: String,
    pub groups: Vec<String>,
    pub created_at: String,
    pub expires_at: String,
    pub consumed_at: Option<String>,
}

type InvitationRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
);

fn invitation_from_row(r: InvitationRow) -> Invitation {
    Invitation {
        id: r.0,
        email: r.1,
        name: r.2,
        groups: serde_json::from_str::<Vec<String>>(&r.3).unwrap_or_default(),
        created_at: r.4,
        expires_at: r.5,
        consumed_at: r.7,
    }
}

const INVITATION_COLS: &str =
    "id, email, name, groups, created_at, expires_at, token_digest, consumed_at";

pub async fn create_invitation(
    pool: &SqlitePool,
    email: &str,
    name: &str,
    groups: &[String],
) -> Result<(Invitation, String), sqlx::Error> {
    let id = crate::models::new_id();
    let token = random_token("nii_");
    let now = now_iso();
    let expires = expiry_in(INVITATION_TTL_SECS);
    sqlx::query(
        "INSERT INTO identity_invitation (id, token_digest, email, name, groups, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(digest(&token))
    .bind(email.trim())
    .bind(name.trim())
    .bind(serde_json::to_string(groups).unwrap_or_else(|_| "[]".into()))
    .bind(&now)
    .bind(&expires)
    .execute(pool)
    .await?;
    Ok((
        Invitation {
            id,
            email: email.trim().to_string(),
            name: name.trim().to_string(),
            groups: groups.to_vec(),
            created_at: now,
            expires_at: expires,
            consumed_at: None,
        },
        token,
    ))
}

pub async fn list_invitations(pool: &SqlitePool) -> Result<Vec<Invitation>, sqlx::Error> {
    let sql = format!("SELECT {INVITATION_COLS} FROM identity_invitation ORDER BY created_at DESC");
    let rows: Vec<InvitationRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(invitation_from_row).collect())
}

pub async fn revoke_invitation(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM identity_invitation WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn peek_invitation(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<Invitation>, sqlx::Error> {
    if token.is_empty() || token.len() > 256 {
        return Ok(None);
    }
    let now = now_iso();
    let sql = format!(
        "SELECT {INVITATION_COLS} FROM identity_invitation \
         WHERE token_digest = ? AND consumed_at IS NULL AND expires_at > ?"
    );
    let row: Option<InvitationRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(digest(token))
        .bind(&now)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(invitation_from_row))
}

pub async fn consume_invitation(
    conn: &mut SqliteConnection,
    token: &str,
) -> Result<Option<Invitation>, sqlx::Error> {
    let now = now_iso();
    let sql = format!(
        "UPDATE identity_invitation SET consumed_at = ? \
         WHERE token_digest = ? AND consumed_at IS NULL AND expires_at > ? \
         RETURNING {INVITATION_COLS}"
    );
    let row: Option<InvitationRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&now)
        .bind(digest(token))
        .bind(&now)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.map(invitation_from_row))
}

// ---------------------------------------------------------------------------
// OIDC clients
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Client {
    pub id: String,
    pub name: String,
    pub secret_hash: Option<String>,
    pub public: bool,
    pub redirect_uris: Vec<String>,
    pub post_logout_redirect_uris: Vec<String>,
    pub allowed_groups: Vec<String>,
    pub open_to_all: bool,
    pub created_at: String,
    pub updated_at: String,
}

type ClientRow = (
    String,
    String,
    Option<String>,
    i64,
    String,
    String,
    String,
    i64,
    String,
    String,
);

const CLIENT_COLS: &str = "id, name, secret_hash, public, redirect_uris, post_logout_redirect_uris, allowed_groups, open_to_all, created_at, updated_at";

fn client_from_row(r: ClientRow) -> Client {
    Client {
        id: r.0,
        name: r.1,
        secret_hash: r.2,
        public: r.3 != 0,
        redirect_uris: serde_json::from_str(&r.4).unwrap_or_default(),
        post_logout_redirect_uris: serde_json::from_str(&r.5).unwrap_or_default(),
        allowed_groups: serde_json::from_str(&r.6).unwrap_or_default(),
        open_to_all: r.7 != 0,
        created_at: r.8,
        updated_at: r.9,
    }
}

pub struct NewClient {
    pub name: String,
    pub public: bool,
    pub redirect_uris: Vec<String>,
    pub post_logout_redirect_uris: Vec<String>,
    pub allowed_groups: Vec<String>,
    pub open_to_all: bool,
}

pub async fn create_client(
    pool: &SqlitePool,
    new: NewClient,
) -> Result<(Client, Option<String>), sqlx::Error> {
    let id = format!("cid_{}", crate::models::new_id().replace('-', ""));
    let secret = if new.public {
        None
    } else {
        Some(random_token("cis_"))
    };
    let secret_hash = secret.as_deref().map(digest);
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_client (id, name, secret_hash, public, redirect_uris, post_logout_redirect_uris, allowed_groups, open_to_all, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(new.name.trim())
    .bind(&secret_hash)
    .bind(i64::from(new.public))
    .bind(serde_json::to_string(&new.redirect_uris).unwrap_or_else(|_| "[]".into()))
    .bind(serde_json::to_string(&new.post_logout_redirect_uris).unwrap_or_else(|_| "[]".into()))
    .bind(serde_json::to_string(&new.allowed_groups).unwrap_or_else(|_| "[]".into()))
    .bind(i64::from(new.open_to_all))
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    let client = get_client(pool, &id).await?.expect("fresh client");
    Ok((client, secret))
}

pub async fn get_client(pool: &SqlitePool, id: &str) -> Result<Option<Client>, sqlx::Error> {
    let sql = format!("SELECT {CLIENT_COLS} FROM identity_client WHERE id = ?");
    let row: Option<ClientRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(client_from_row))
}

pub async fn list_clients(pool: &SqlitePool) -> Result<Vec<Client>, sqlx::Error> {
    let sql = format!("SELECT {CLIENT_COLS} FROM identity_client ORDER BY created_at, id");
    let rows: Vec<ClientRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(client_from_row).collect())
}

#[derive(Debug, Clone, Default)]
pub struct ClientPatch {
    pub name: Option<String>,
    pub redirect_uris: Option<Vec<String>>,
    pub post_logout_redirect_uris: Option<Vec<String>>,
    pub allowed_groups: Option<Vec<String>>,
    pub open_to_all: Option<bool>,
}

pub async fn update_client(
    pool: &SqlitePool,
    id: &str,
    patch: &ClientPatch,
) -> Result<Option<Client>, sqlx::Error> {
    let Some(mut c) = get_client(pool, id).await? else {
        return Ok(None);
    };
    if let Some(name) = &patch.name {
        c.name = name.trim().to_string();
    }
    if let Some(v) = &patch.redirect_uris {
        c.redirect_uris = v.clone();
    }
    if let Some(v) = &patch.post_logout_redirect_uris {
        c.post_logout_redirect_uris = v.clone();
    }
    if let Some(v) = &patch.allowed_groups {
        c.allowed_groups = v.clone();
    }
    if let Some(v) = patch.open_to_all {
        c.open_to_all = v;
    }
    let now = now_iso();
    sqlx::query(
        "UPDATE identity_client SET name = ?, redirect_uris = ?, post_logout_redirect_uris = ?, allowed_groups = ?, open_to_all = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&c.name)
    .bind(serde_json::to_string(&c.redirect_uris).unwrap_or_else(|_| "[]".into()))
    .bind(serde_json::to_string(&c.post_logout_redirect_uris).unwrap_or_else(|_| "[]".into()))
    .bind(serde_json::to_string(&c.allowed_groups).unwrap_or_else(|_| "[]".into()))
    .bind(i64::from(c.open_to_all))
    .bind(&now)
    .bind(id)
    .execute(pool)
    .await?;
    c.updated_at = now;
    Ok(Some(c))
}

pub async fn rotate_client_secret(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let Some(client) = get_client(pool, id).await? else {
        return Ok(None);
    };
    if client.public {
        return Ok(None);
    }
    let secret = random_token("cis_");
    sqlx::query("UPDATE identity_client SET secret_hash = ?, updated_at = ? WHERE id = ?")
        .bind(digest(&secret))
        .bind(now_iso())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(Some(secret))
}

pub async fn delete_client(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM identity_client WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Whether `user_id` is allowed to use `client`: open clients admit every
/// active user; restricted clients need at least one intersecting group. A
/// fresh client with neither admits nobody.
pub async fn client_allows_user(
    pool: &SqlitePool,
    client: &Client,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    if client.open_to_all {
        return Ok(true);
    }
    if client.allowed_groups.is_empty() {
        return Ok(false);
    }
    let groups = user_group_ids(pool, user_id).await?;
    Ok(client
        .allowed_groups
        .iter()
        .any(|allowed| groups.iter().any(|g| g == allowed)))
}

// ---------------------------------------------------------------------------
// Consents
// ---------------------------------------------------------------------------

pub async fn consent_scopes(
    pool: &SqlitePool,
    client_id: &str,
    user_id: &str,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT scopes FROM identity_consent WHERE client_id = ? AND user_id = ?")
            .bind(client_id)
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|r| serde_json::from_str::<Vec<String>>(&r.0).unwrap_or_default()))
}

pub async fn save_consent(
    conn: &mut SqliteConnection,
    client_id: &str,
    user_id: &str,
    scopes: &[String],
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_consent (client_id, user_id, scopes, granted_at) VALUES (?, ?, ?, ?) \
         ON CONFLICT(client_id, user_id) DO UPDATE SET scopes = excluded.scopes, granted_at = excluded.granted_at",
    )
    .bind(client_id)
    .bind(user_id)
    .bind(serde_json::to_string(scopes).unwrap_or_else(|_| "[]".into()))
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn connected_apps(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<ConnectedApp>, sqlx::Error> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT c.id, c.name, s.scopes, s.granted_at \
         FROM identity_consent s JOIN identity_client c ON c.id = s.client_id \
         WHERE s.user_id = ? ORDER BY s.granted_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| ConnectedApp {
            client_id: r.0,
            name: r.1,
            scopes: serde_json::from_str(&r.2).unwrap_or_default(),
            granted_at: r.3,
        })
        .collect())
}

#[derive(Debug, Clone)]
pub struct ConnectedApp {
    pub client_id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub granted_at: String,
}

/// Disconnect one app from the account page: drop the consent and revoke
/// every access/refresh token this user holds for that client.
pub async fn disconnect_app(
    pool: &SqlitePool,
    user_id: &str,
    client_id: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let now = now_iso();
    let res = sqlx::query("DELETE FROM identity_consent WHERE client_id = ? AND user_id = ?")
        .bind(client_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE identity_access_token SET revoked_at = COALESCE(revoked_at, ?) WHERE client_id = ? AND user_id = ?")
        .bind(&now)
        .bind(client_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE identity_refresh_token SET revoked_at = COALESCE(revoked_at, ?) WHERE client_id = ? AND user_id = ?")
        .bind(&now)
        .bind(client_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(res.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Authorization codes
// ---------------------------------------------------------------------------

pub struct NewAuthCode<'a> {
    pub client_id: &'a str,
    pub user_id: &'a str,
    pub redirect_uri: &'a str,
    pub scopes: &'a [String],
    pub nonce: Option<&'a str>,
    pub code_challenge: Option<&'a str>,
    pub code_challenge_method: Option<&'a str>,
    pub auth_time: i64,
}

pub async fn mint_auth_code(
    conn: &mut SqliteConnection,
    new: &NewAuthCode<'_>,
) -> Result<String, sqlx::Error> {
    let id = crate::models::new_id();
    let code = random_token("nic_");
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_auth_code (id, code_digest, client_id, user_id, redirect_uri, scopes, nonce, code_challenge, code_challenge_method, auth_time, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(digest(&code))
    .bind(new.client_id)
    .bind(new.user_id)
    .bind(new.redirect_uri)
    .bind(serde_json::to_string(new.scopes).unwrap_or_else(|_| "[]".into()))
    .bind(new.nonce)
    .bind(new.code_challenge)
    .bind(new.code_challenge_method)
    .bind(new.auth_time)
    .bind(&now)
    .bind(expiry_in(AUTH_CODE_TTL_SECS))
    .execute(&mut *conn)
    .await?;
    Ok(code)
}

#[derive(Debug, Clone)]
pub struct AuthCodeClaims {
    pub client_id: String,
    pub user_id: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub nonce: Option<String>,
    pub code_challenge: Option<String>,
    pub code_challenge_method: Option<String>,
    pub auth_time: i64,
}

type AuthCodeRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
);

/// Atomically consume a code; unknown, expired, replayed, or wrong-client
/// codes all answer `None`.
pub async fn consume_auth_code(
    conn: &mut SqliteConnection,
    code: &str,
) -> Result<Option<AuthCodeClaims>, sqlx::Error> {
    let now = now_iso();
    let row: Option<AuthCodeRow> = sqlx::query_as(
        "UPDATE identity_auth_code SET consumed_at = ? \
         WHERE code_digest = ? AND consumed_at IS NULL AND expires_at > ? \
         RETURNING client_id, user_id, redirect_uri, scopes, nonce, code_challenge, code_challenge_method, auth_time",
    )
    .bind(&now)
    .bind(digest(code))
    .bind(&now)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|r| AuthCodeClaims {
        client_id: r.0,
        user_id: r.1,
        redirect_uri: r.2,
        scopes: serde_json::from_str(&r.3).unwrap_or_default(),
        nonce: r.4,
        code_challenge: r.5,
        code_challenge_method: r.6,
        auth_time: r.7,
    }))
}

// ---------------------------------------------------------------------------
// Refresh tokens
// ---------------------------------------------------------------------------

pub async fn mint_refresh_token(
    conn: &mut SqliteConnection,
    family_id: Option<&str>,
    client_id: &str,
    user_id: &str,
    scopes: &[String],
    auth_time: i64,
) -> Result<String, sqlx::Error> {
    let id = crate::models::new_id();
    let family = family_id
        .map(str::to_string)
        .unwrap_or_else(crate::models::new_id);
    let token = random_token("nir_");
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_refresh_token \
         (id, family_id, token_digest, client_id, user_id, scopes, auth_time, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&family)
    .bind(digest(&token))
    .bind(client_id)
    .bind(user_id)
    .bind(serde_json::to_string(scopes).unwrap_or_else(|_| "[]".into()))
    .bind(auth_time)
    .bind(&now)
    .bind(expiry_in(REFRESH_TOKEN_TTL_SECS))
    .execute(&mut *conn)
    .await?;
    Ok(token)
}

#[derive(Debug, Clone)]
pub struct RefreshRecord {
    pub family_id: String,
    pub user_id: String,
    pub scopes: Vec<String>,
    /// Original passkey assertion / login time in Unix seconds.
    pub auth_time: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshError {
    Invalid,
    Reuse,
}

type RefreshRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    i64,
);

/// Claim a refresh token: a consumed token is reuse (the family is revoked);
/// revoked/expired/wrong-client/user-disabled tokens read as invalid.
pub async fn claim_refresh_token(
    conn: &mut SqliteConnection,
    token: &str,
    client_id: &str,
) -> Result<RefreshRecord, RefreshError> {
    let now = now_iso();
    let row: Option<RefreshRow> = sqlx::query_as(
        "SELECT family_id, client_id, user_id, scopes, consumed_at, revoked_at, expires_at, auth_time \
         FROM identity_refresh_token WHERE token_digest = ?",
    )
    .bind(digest(token))
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| RefreshError::Invalid)?;
    let Some((
        family_id,
        stored_client,
        user_id,
        scopes,
        consumed_at,
        revoked_at,
        expires_at,
        auth_time,
    )) = row
    else {
        return Err(RefreshError::Invalid);
    };
    if consumed_at.is_some() {
        let _ = sqlx::query(
            "UPDATE identity_refresh_token SET revoked_at = COALESCE(revoked_at, ?) WHERE family_id = ?",
        )
        .bind(&now)
        .bind(&family_id)
        .execute(&mut *conn)
        .await;
        return Err(RefreshError::Reuse);
    }
    if revoked_at.is_some() || expires_at <= now {
        return Err(RefreshError::Invalid);
    }
    if stored_client != client_id {
        return Err(RefreshError::Invalid);
    }
    let active: Option<(Option<String>,)> =
        sqlx::query_as("SELECT disabled_at FROM identity_user WHERE id = ?")
            .bind(&user_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|_| RefreshError::Invalid)?;
    let Some((disabled_at,)) = active else {
        return Err(RefreshError::Invalid);
    };
    if disabled_at.is_some() {
        return Err(RefreshError::Invalid);
    }
    let res = sqlx::query(
        "UPDATE identity_refresh_token SET consumed_at = ? WHERE token_digest = ? AND consumed_at IS NULL",
    )
    .bind(&now)
    .bind(digest(token))
    .execute(&mut *conn)
    .await
    .map_err(|_| RefreshError::Invalid)?;
    if res.rows_affected() == 0 {
        return Err(RefreshError::Reuse);
    }
    Ok(RefreshRecord {
        family_id,
        user_id,
        scopes: serde_json::from_str(&scopes).unwrap_or_default(),
        auth_time,
    })
}

// ---------------------------------------------------------------------------
// Access tokens
// ---------------------------------------------------------------------------

pub async fn mint_access_token(
    conn: &mut SqliteConnection,
    client_id: &str,
    user_id: &str,
    scopes: &[String],
) -> Result<String, sqlx::Error> {
    let id = crate::models::new_id();
    let token = random_token("nia_");
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_access_token (id, token_digest, client_id, user_id, scopes, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(digest(&token))
    .bind(client_id)
    .bind(user_id)
    .bind(serde_json::to_string(scopes).unwrap_or_else(|_| "[]".into()))
    .bind(&now)
    .bind(expiry_in(ACCESS_TOKEN_TTL_SECS))
    .execute(&mut *conn)
    .await?;
    Ok(token)
}

#[derive(Debug, Clone)]
pub struct AccessTokenView {
    pub client_id: String,
    pub user_id: String,
    pub scopes: Vec<String>,
}

pub async fn resolve_access_token(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<AccessTokenView>, sqlx::Error> {
    if token.is_empty() || token.len() > 256 {
        return Ok(None);
    }
    let now = now_iso();
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT a.client_id, a.user_id, a.scopes \
         FROM identity_access_token a JOIN identity_user u ON u.id = a.user_id \
         WHERE a.token_digest = ? AND a.revoked_at IS NULL AND a.expires_at > ? AND u.disabled_at IS NULL",
    )
    .bind(digest(token))
    .bind(&now)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| AccessTokenView {
        client_id: r.0,
        user_id: r.1,
        scopes: serde_json::from_str(&r.2).unwrap_or_default(),
    }))
}

// ---------------------------------------------------------------------------
// OIDC signing keys
// ---------------------------------------------------------------------------

pub struct SigningKeyRow {
    pub kid: String,
    pub alg: String,
    pub nonce: Vec<u8>,
    pub sealed_private: Vec<u8>,
    pub public_jwk: String,
    pub created_at: String,
    pub retired_at: Option<String>,
}

type SigningKeyDbRow = (
    String,
    String,
    Vec<u8>,
    Vec<u8>,
    String,
    String,
    Option<String>,
);

pub async fn active_signing_key(pool: &SqlitePool) -> Result<Option<SigningKeyRow>, sqlx::Error> {
    let row: Option<SigningKeyDbRow> = sqlx::query_as(
            "SELECT kid, alg, nonce, sealed_private, public_jwk, created_at, retired_at \
             FROM identity_signing_key WHERE retired_at IS NULL ORDER BY created_at DESC, kid DESC LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
    Ok(row.map(signing_row))
}

fn signing_row(r: SigningKeyDbRow) -> SigningKeyRow {
    SigningKeyRow {
        kid: r.0,
        alg: r.1,
        nonce: r.2,
        sealed_private: r.3,
        public_jwk: r.4,
        created_at: r.5,
        retired_at: r.6,
    }
}

pub async fn list_signing_keys(pool: &SqlitePool) -> Result<Vec<SigningKeyRow>, sqlx::Error> {
    let rows: Vec<SigningKeyDbRow> = sqlx::query_as(
        "SELECT kid, alg, nonce, sealed_private, public_jwk, created_at, retired_at \
             FROM identity_signing_key ORDER BY created_at DESC, kid DESC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(signing_row).collect())
}

pub async fn insert_signing_key(
    pool: &SqlitePool,
    kid: &str,
    nonce: &[u8],
    sealed_private: &[u8],
    public_jwk: &str,
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    sqlx::query(
        "UPDATE identity_signing_key SET retired_at = COALESCE(retired_at, ?) WHERE retired_at IS NULL",
    )
    .bind(&now)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO identity_signing_key (kid, alg, nonce, sealed_private, public_jwk, created_at) \
         VALUES (?, 'ES256', ?, ?, ?, ?)",
    )
    .bind(kid)
    .bind(nonce)
    .bind(sealed_private)
    .bind(public_jwk)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Edge hand-off tables (owned by identity::edge)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct EdgeConsent {
    pub project_id: String,
    pub host: String,
    pub granted_at: String,
    pub project_name: String,
}

pub async fn edge_consent_exists(
    pool: &SqlitePool,
    user_id: &str,
    project_id: &str,
) -> Result<bool, sqlx::Error> {
    let row: Option<(i64,)> =
        sqlx::query_as("SELECT 1 FROM identity_edge_consent WHERE user_id = ? AND project_id = ?")
            .bind(user_id)
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.is_some())
}

pub async fn save_edge_consent(
    conn: &mut SqliteConnection,
    user_id: &str,
    project_id: &str,
    host: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO identity_edge_consent (user_id, project_id, host, granted_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(user_id, project_id) DO UPDATE SET host = excluded.host, granted_at = excluded.granted_at",
    )
    .bind(user_id)
    .bind(project_id)
    .bind(host)
    .bind(now_iso())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn list_edge_consents(
    pool: &SqlitePool,
    user_id: &str,
) -> Result<Vec<EdgeConsent>, sqlx::Error> {
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT c.project_id, c.host, c.granted_at, COALESCE(a.name, a.slug) \
         FROM identity_edge_consent c LEFT JOIN app a ON a.id = c.project_id \
         WHERE c.user_id = ? ORDER BY c.granted_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| EdgeConsent {
            project_name: r.3.unwrap_or_else(|| r.0.clone()),
            project_id: r.0,
            host: r.1,
            granted_at: r.2,
        })
        .collect())
}

/// Revoke a project consent and kill every edge session this user holds on
/// that project.
pub async fn revoke_edge_consent(
    pool: &SqlitePool,
    user_id: &str,
    project_id: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let now = now_iso();
    let deleted =
        sqlx::query("DELETE FROM identity_edge_consent WHERE user_id = ? AND project_id = ?")
            .bind(user_id)
            .bind(project_id)
            .execute(&mut *tx)
            .await?;
    sqlx::query(
        "UPDATE identity_edge_session SET revoked_at = COALESCE(revoked_at, ?) \
         WHERE user_id = ? AND project_id = ?",
    )
    .bind(&now)
    .bind(user_id)
    .bind(project_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(deleted.rows_affected() > 0)
}

pub async fn insert_edge_code(
    pool: &SqlitePool,
    code_digest: &str,
    user_id: &str,
    project_id: &str,
    host: &str,
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_edge_code (id, code_digest, user_id, project_id, host, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(crate::models::new_id())
    .bind(code_digest)
    .bind(user_id)
    .bind(project_id)
    .bind(host)
    .bind(&now)
    .bind(expiry_in(EDGE_CODE_TTL_SECS))
    .execute(pool)
    .await?;
    Ok(())
}

#[allow(dead_code)]
pub async fn insert_edge_session(
    pool: &SqlitePool,
    token_digest: &str,
    user_id: &str,
    project_id: &str,
    host: &str,
) -> Result<(), sqlx::Error> {
    let now = now_iso();
    sqlx::query(
        "INSERT INTO identity_edge_session \
         (id, token_digest, user_id, project_id, host, created_at, last_seen_at, idle_expires_at, absolute_expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(crate::models::new_id())
    .bind(token_digest)
    .bind(user_id)
    .bind(project_id)
    .bind(host)
    .bind(&now)
    .bind(&now)
    .bind(expiry_in(EDGE_SESSION_IDLE_SECS))
    .bind(expiry_in(EDGE_SESSION_ABSOLUTE_SECS))
    .execute(pool)
    .await?;
    Ok(())
}
