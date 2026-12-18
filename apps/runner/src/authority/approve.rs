//! One-use local approval challenges for browser-direct pairing
//! (stack spec §4.3).
//!
//! The operator approves over the mode-0600 Unix admin socket, which reserves
//! an approval; the browser redeems the code with its PKCE verifier, and
//! redemption mints the user-scoped grant. Only the SHA-256 digest of a code
//! is stored, and redemption always requires the S256 verifier — a bare
//! code never suffices. Redemption is one `BEGIN IMMEDIATE` transaction
//! (claim, mint, ok-audit together), so a code is never spent twice, even
//! under concurrent redemption. Refused redemptions are audited best-effort
//! after rollback.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::Utc;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::{
    bearer_digest, begin_immediate, create_grant_with_origin, parse_scopes, scopes_json,
    write_audit, AuditEntry, GrantMeta, NewGrant, Resource, Scope, ADMIN_MUTATE,
};
use crate::models::now_iso;

/// What [`create_approval`] reserves: the grant the code will mint on
/// redemption. Browser approvals are operator-scoped by construction: the
/// principal must be an `operator` (CI/agent keys can never sponsor a
/// browser grant). `ttl_secs` bounds the code's lifetime (capped at 10 min);
/// `grant_ttl_secs` bounds the minted grant's lifetime (stack spec §4.4: 24 h
/// by default — the grant itself expires, not just the code).
pub struct NewApproval {
    pub principal_id: String,
    pub scopes: Vec<Scope>,
    pub resource: Resource,
    pub ttl_secs: i64,
    pub grant_ttl_secs: i64,
}

/// Default lifetime of a grant minted from a host approval (stack spec §4.4):
/// 24 h. Pre-existing grants without an expiry keep working.
pub const DEFAULT_PAIRING_GRANT_TTL_SECS: i64 = 86_400;

/// The longest a pairing code stays redeemable: relayed out of band within
/// seconds, a code older than 10 min is stale no matter the grant TTL.
pub const MAX_APPROVAL_CODE_TTL_SECS: i64 = 600;

/// Why issuance refused to reserve.
#[derive(Debug, thiserror::Error)]
pub enum IssueError {
    #[error("unknown principal")]
    UnknownPrincipal,
    #[error("approvals require an operator principal")]
    ForbiddenKind,
    #[error("code challenge must be a 43-character base64url S256 challenge")]
    ChallengeInvalid,
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Why [`consume_approval`] refused to mint.
#[derive(Debug, thiserror::Error)]
pub enum ConsumeError {
    #[error("approval code not found")]
    NotFound,
    #[error("approval code already consumed")]
    Consumed,
    #[error("approval code expired")]
    Expired,
    #[error("PKCE verifier must be 43..=128 base64url characters")]
    InvalidVerifier,
    #[error("PKCE verifier does not match the challenge")]
    VerifierMismatch,
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// The S256 PKCE challenge for a verifier: base64url of its SHA-256.
pub fn pkce_challenge(verifier: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hasher.finalize())
}

/// RFC 7636 verifier alphabet (`A-Z a-z 0-9 - . _ ~`), 43..=128 chars.
fn valid_verifier(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// An S256 challenge is always 32 bytes as unpadded base64url: 43 chars.
fn valid_challenge(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn mint_code() -> String {
    let bytes: [u8; 16] = rand::random();
    let mut out = String::with_capacity(35);
    out.push_str("ap_");
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Reserve an approval: returns the one-time code. The `code_challenge` is
/// a mandatory S256 challenge; redemption requires the matching verifier.
/// Only `operator` principals can sponsor approvals.
#[cfg(test)]
pub async fn create_approval(
    pool: &SqlitePool,
    approval: &NewApproval,
    code_challenge: &str,
) -> Result<String, IssueError> {
    let mut tx = begin_immediate(pool).await?;
    let code = create_approval_in(&mut tx, approval, code_challenge).await?;
    tx.commit().await?;
    Ok(code)
}

/// The in-transaction half of issuance, for callers that already hold
/// `BEGIN IMMEDIATE` and audit alongside.
pub(crate) async fn create_approval_in(
    conn: &mut sqlx::SqliteConnection,
    approval: &NewApproval,
    code_challenge: &str,
) -> Result<String, IssueError> {
    if !valid_challenge(code_challenge) {
        return Err(IssueError::ChallengeInvalid);
    }
    approval_principal_ok(&mut *conn, &approval.principal_id).await?;
    let code = mint_code();
    insert_approval(&mut *conn, approval, code_challenge, &code).await?;
    sqlx::query(
        "INSERT INTO approval_grant_ttl (code_digest, grant_ttl_secs, created_at) VALUES (?, ?, ?)",
    )
    .bind(bearer_digest(&code))
    .bind(approval.grant_ttl_secs)
    .bind(now_iso())
    .execute(&mut *conn)
    .await?;
    Ok(code)
}

async fn approval_principal_ok<'e, E>(executor: E, principal_id: &str) -> Result<(), IssueError>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let kind: Option<String> =
        sqlx::query_scalar("SELECT kind FROM principal WHERE id = ? AND disabled_at IS NULL")
            .bind(principal_id)
            .fetch_optional(executor)
            .await?;
    match kind.as_deref() {
        Some("operator") => Ok(()),
        Some(_) => Err(IssueError::ForbiddenKind),
        None => Err(IssueError::UnknownPrincipal),
    }
}

async fn insert_approval<'e, E>(
    executor: E,
    approval: &NewApproval,
    code_challenge: &str,
    code: &str,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let now = now_iso();
    let expires = (Utc::now()
        + chrono::Duration::seconds(approval.ttl_secs.min(MAX_APPROVAL_CODE_TTL_SECS)))
    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let (resource_type, project_id, target_id) = approval.resource.parts();
    sqlx::query(
        "INSERT INTO approval (code_digest, code_challenge, principal_id, scopes, resource_type, \
         project_id, target_id, expires_at, consumed_at, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, ?)",
    )
    .bind(bearer_digest(code))
    .bind(code_challenge)
    .bind(&approval.principal_id)
    .bind(scopes_json(&approval.scopes))
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(&expires)
    .bind(&now)
    .execute(executor)
    .await?;
    Ok(())
}

/// One approval row as the read-only validation sees it: the reserved grant
/// plus the claim state and the sponsor's standing.
type ApprovalView = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The validated half of a view: everything the mint needs.
struct ValidatedApproval {
    principal_id: String,
    scopes_json: String,
    resource: Resource,
}

/// Check a view without taking any lock: sponsor standing, claim state,
/// expiry, then the PKCE match. Anything off fails closed.
fn validate_view(view: &ApprovalView, verifier: &str) -> Result<ValidatedApproval, ConsumeError> {
    let (
        principal_id,
        scopes_json,
        resource_type,
        project_id,
        target_id,
        challenge,
        consumed_at,
        expires_at,
        kind,
        disabled_at,
    ) = view;
    if kind.as_deref() != Some("operator") || disabled_at.is_some() {
        return Err(ConsumeError::NotFound);
    }
    if consumed_at.is_some() {
        return Err(ConsumeError::Consumed);
    }
    if expires_at.clone().unwrap_or_default() <= now_iso() {
        return Err(ConsumeError::Expired);
    }
    if pkce_challenge(verifier) != challenge.as_deref().unwrap_or("") {
        return Err(ConsumeError::VerifierMismatch);
    }
    let resource = Resource::read(
        resource_type.as_deref().unwrap_or(""),
        project_id.clone(),
        target_id.clone(),
    )
    .ok_or(ConsumeError::NotFound)?;
    Ok(ValidatedApproval {
        principal_id: principal_id.clone(),
        scopes_json: scopes_json.clone().unwrap_or_default(),
        resource,
    })
}

/// Redeem a code for its grant. Existence, sponsor standing, expiry, and the
/// PKCE match are verified read-only with no locks held; only the claim
/// itself takes the [`ADMIN_MUTATE`] fence and one managed `BEGIN IMMEDIATE`
/// transaction, which mints the bearer and writes the ok-audit together and
/// rolls back on drop. Returns the grant meta plus the bearer, shown once.
/// Refusals audit `refused` best-effort — except anonymous ones (empty
/// actor), which never touch the durable trail.
pub async fn consume_approval(
    pool: &SqlitePool,
    actor: &str,
    code: &str,
    verifier: &str,
) -> Result<(GrantMeta, String), ConsumeError> {
    if !valid_verifier(verifier) {
        refused_audit(pool, actor).await;
        return Err(ConsumeError::InvalidVerifier);
    }
    let digest = bearer_digest(code);
    let row: Option<ApprovalView> = sqlx::query_as(
        "SELECT a.principal_id, a.scopes, a.resource_type, a.project_id, a.target_id, \
         a.code_challenge, a.consumed_at, a.expires_at, p.kind, p.disabled_at \
         FROM approval a JOIN principal p ON p.id = a.principal_id \
         WHERE a.code_digest = ?",
    )
    .bind(&digest)
    .fetch_optional(pool)
    .await?;
    let Some(view) = row else {
        refused_audit(pool, actor).await;
        return Err(ConsumeError::NotFound);
    };
    let validated = match validate_view(&view, verifier) {
        Ok(validated) => validated,
        Err(e) => {
            refused_audit(pool, actor).await;
            return Err(e);
        }
    };
    let _guard = ADMIN_MUTATE.lock().await;
    let mut tx = begin_immediate(pool).await?;
    let claimed = sqlx::query(
        "UPDATE approval SET consumed_at = ? \
         WHERE code_digest = ? AND consumed_at IS NULL AND expires_at > ?",
    )
    .bind(now_iso())
    .bind(&digest)
    .bind(now_iso())
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        // Lost a concurrent race, or crossed expiry mid-flight: drop the
        // (writeless) transaction, then re-read for the exact verdict.
        drop(tx);
        let state: Option<(Option<String>, String)> =
            sqlx::query_as("SELECT consumed_at, expires_at FROM approval WHERE code_digest = ?")
                .bind(&digest)
                .fetch_optional(pool)
                .await?;
        refused_audit(pool, actor).await;
        return Err(match state {
            Some((Some(_), _)) => ConsumeError::Consumed,
            _ => ConsumeError::Expired,
        });
    }
    let grant_ttl: Option<i64> =
        sqlx::query_scalar("SELECT grant_ttl_secs FROM approval_grant_ttl WHERE code_digest = ?")
            .bind(&digest)
            .fetch_optional(&mut *tx)
            .await?;
    sqlx::query("DELETE FROM approval_grant_ttl WHERE code_digest = ?")
        .bind(&digest)
        .execute(&mut *tx)
        .await?;
    // A missing row is a pre-feature approval: 24 h, like every new one.
    let grant_ttl = grant_ttl.unwrap_or(DEFAULT_PAIRING_GRANT_TTL_SECS).max(1);
    let grant_expires_at = (Utc::now() + chrono::Duration::seconds(grant_ttl))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let (meta, bearer) = create_grant_with_origin(
        &mut *tx,
        &NewGrant {
            principal_id: validated.principal_id,
            label: String::new(),
            scopes: super::parse_scopes(&validated.scopes_json),
            resource: validated.resource,
            expires_at: Some(grant_expires_at),
        },
        "pairing",
    )
    .await?;
    let (_, project_id, target_id) = meta.resource.parts();
    write_audit(
        &mut *tx,
        &AuditEntry {
            // An empty actor is the public pairing route: attribute the mint
            // to the identified principal rather than auditing it anonymous.
            actor_id: if actor.is_empty() {
                meta.principal_id.clone()
            } else {
                actor.to_string()
            },
            grant_id: meta.id.clone(),
            action: "approval.consume".to_string(),
            project_id: project_id.map(str::to_owned),
            target_id: target_id.map(str::to_owned),
            sha: None,
            scopes: meta.scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await?;
    tx.commit().await?;
    Ok((meta, bearer))
}

/// Redeem an approval for a Void browser login (stack spec §13). The operator
/// pastes the `ap_…` code minted by `noite-runner admin approve create …
/// --challenge <the login page's challenge>`; matching is on challenge
/// equality, never a verifier (the operator never held one — the CLI does,
/// and it redeems the login code, not this one). Claims single-use under the
/// same fence and returns the reserved principal/scopes/resource; the caller
/// mints, capped to its own needs. Anything off fails closed like the
/// pairing path.
pub async fn consume_approval_for_challenge(
    pool: &SqlitePool,
    actor: &str,
    code: &str,
    challenge: &str,
) -> Result<(String, Vec<Scope>, Resource), ConsumeError> {
    if challenge.len() != 43 || code.is_empty() {
        refused_audit(pool, actor).await;
        return Err(ConsumeError::NotFound);
    }
    let digest = bearer_digest(code);
    let row: Option<ApprovalView> = sqlx::query_as(
        "SELECT a.principal_id, a.scopes, a.resource_type, a.project_id, a.target_id, \
         a.code_challenge, a.consumed_at, a.expires_at, p.kind, p.disabled_at \
         FROM approval a JOIN principal p ON p.id = a.principal_id \
         WHERE a.code_digest = ?",
    )
    .bind(&digest)
    .fetch_optional(pool)
    .await?;
    let Some(view) = row else {
        refused_audit(pool, actor).await;
        return Err(ConsumeError::NotFound);
    };
    let (
        principal_id,
        scopes_json,
        resource_type,
        project_id,
        target_id,
        code_challenge,
        consumed_at,
        expires_at,
        kind,
        disabled_at,
    ) = &view;
    if kind.as_deref() != Some("operator") || disabled_at.is_some() {
        refused_audit(pool, actor).await;
        return Err(ConsumeError::NotFound);
    }
    if consumed_at.is_some() {
        refused_audit(pool, actor).await;
        return Err(ConsumeError::Consumed);
    }
    if expires_at.clone().unwrap_or_default() <= now_iso() {
        refused_audit(pool, actor).await;
        return Err(ConsumeError::Expired);
    }
    if code_challenge.as_deref().unwrap_or("") != challenge {
        refused_audit(pool, actor).await;
        return Err(ConsumeError::VerifierMismatch);
    }
    let resource = Resource::read(
        resource_type.as_deref().unwrap_or(""),
        project_id.clone(),
        target_id.clone(),
    )
    .ok_or_else(|| ConsumeError::NotFound)?;
    let scopes = parse_scopes(scopes_json.as_deref().unwrap_or(""));
    let _guard = ADMIN_MUTATE.lock().await;
    let mut tx = begin_immediate(pool).await?;
    let claimed = sqlx::query(
        "UPDATE approval SET consumed_at = ? \
         WHERE code_digest = ? AND consumed_at IS NULL AND expires_at > ?",
    )
    .bind(now_iso())
    .bind(&digest)
    .bind(now_iso())
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() == 0 {
        drop(tx);
        refused_audit(pool, actor).await;
        return Err(ConsumeError::Consumed);
    }
    let (_, project_id_out, target_id_out) = resource.parts();
    write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: if actor.is_empty() {
                principal_id.clone()
            } else {
                actor.to_string()
            },
            grant_id: String::new(),
            action: "approval.consume".to_string(),
            project_id: project_id_out.map(str::to_owned),
            target_id: target_id_out.map(str::to_owned),
            sha: None,
            scopes: scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await?;
    tx.commit().await?;
    Ok((principal_id.clone(), scopes, resource))
}

/// The resource a challenge-bound approval code reserves, without spending
/// it. The browser-login path peeks first so a code reserved for one
/// project is refused before the single-use claim burns it; the consume
/// below still re-checks after claiming (the check-then-claim window only
/// ever observes an immutable reservation, never a grant of access).
/// Anything off reads as `None`: the caller fails closed the same way.
pub async fn peek_approval_resource_for_challenge(
    pool: &SqlitePool,
    code: &str,
    challenge: &str,
) -> Option<Resource> {
    if challenge.len() != 43 || code.is_empty() {
        return None;
    }
    let digest = bearer_digest(code);
    let row: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT a.resource_type, a.project_id, a.target_id \
         FROM approval a JOIN principal p ON p.id = a.principal_id \
         WHERE a.code_digest = ? AND a.consumed_at IS NULL AND a.expires_at > ? \
         AND a.code_challenge = ? AND p.kind = 'operator' AND p.disabled_at IS NULL",
    )
    .bind(&digest)
    .bind(now_iso())
    .bind(challenge)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let (resource_type, project_id, target_id) = row?;
    Resource::read(
        resource_type.as_deref().unwrap_or(""),
        project_id,
        target_id,
    )
}

/// Best-effort `refused` audit for a rejected redemption, written outside
/// the rolled-back transaction. Shared with the pairing-route entry point.
/// Anonymous refusals (empty actor: the public pairing route) never reach
/// the durable trail — a rejected code must not let an unauthenticated
/// caller grow the database.
pub(crate) async fn refused_audit(pool: &SqlitePool, actor: &str) {
    if actor.is_empty() {
        return;
    }
    let _ = write_audit(
        pool,
        &AuditEntry {
            actor_id: actor.to_string(),
            grant_id: String::new(),
            action: "approval.consume".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: Vec::new(),
            outcome: "refused".to_string(),
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::authority::{authenticate, create_principal};
    use crate::db::connect;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority-approve");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    async fn seed_operator(pool: &SqlitePool, id: &str) {
        create_principal(pool, id, "operator", id)
            .await
            .expect("seed principal");
    }

    fn approval(principal: &str) -> NewApproval {
        NewApproval {
            principal_id: principal.to_string(),
            scopes: vec![Scope::ProjectRead],
            resource: Resource::Project {
                project_id: "proj-a".to_string(),
            },
            ttl_secs: 600,
            grant_ttl_secs: DEFAULT_PAIRING_GRANT_TTL_SECS,
        }
    }

    const VERIFIER: &str = "correct-verifier-that-is-long-enough-0123456789";

    fn challenge() -> String {
        pkce_challenge(VERIFIER)
    }

    #[tokio::test]
    async fn consume_mints_a_working_grant_but_only_once() {
        let (pool, _guard) = pool().await;
        seed_operator(&pool, "p1").await;
        let code = create_approval(&pool, &approval("p1"), &challenge())
            .await
            .expect("approve");
        // Only the digest is stored: the raw code appears nowhere.
        let digest: String = sqlx::query_scalar("SELECT code_digest FROM approval")
            .fetch_one(&pool)
            .await
            .expect("row");
        assert_eq!(digest, bearer_digest(&code));
        let (meta, bearer) = consume_approval(&pool, "test", &code, VERIFIER)
            .await
            .expect("consume");
        let access = authenticate(&pool, &bearer)
            .await
            .expect("db")
            .expect("grant");
        assert_eq!(access.grant_id, meta.id);
        assert!(access.allows(Scope::ProjectRead, Some("proj-a"), Some("t")));
        assert!(matches!(
            consume_approval(&pool, "test", &code, VERIFIER).await,
            Err(ConsumeError::Consumed)
        ));
        assert!(matches!(
            consume_approval(&pool, "test", "ap_missing", VERIFIER).await,
            Err(ConsumeError::NotFound)
        ));
    }

    #[tokio::test]
    async fn pkce_verifier_must_match_and_be_well_formed() {
        let (pool, _guard) = pool().await;
        seed_operator(&pool, "p1").await;
        let code = create_approval(&pool, &approval("p1"), &challenge())
            .await
            .expect("approve");
        assert!(matches!(
            consume_approval(
                &pool,
                "test",
                &code,
                "wrong-verifier-that-is-long-enough-0123456789"
            )
            .await,
            Err(ConsumeError::VerifierMismatch)
        ));
        assert!(matches!(
            consume_approval(&pool, "test", &code, "short").await,
            Err(ConsumeError::InvalidVerifier)
        ));
        // Failed verifiers do not spend the code.
        let (_, bearer) = consume_approval(&pool, "test", &code, VERIFIER)
            .await
            .expect("consume");
        assert!(authenticate(&pool, &bearer).await.expect("db").is_some());
    }

    #[tokio::test]
    async fn issuance_requires_a_real_s256_challenge() {
        let (pool, _guard) = pool().await;
        seed_operator(&pool, "p1").await;
        assert!(matches!(
            create_approval(&pool, &approval("p1"), "not-a-challenge").await,
            Err(IssueError::ChallengeInvalid)
        ));
        assert!(matches!(
            create_approval(&pool, &approval("p1"), "").await,
            Err(IssueError::ChallengeInvalid)
        ));
    }

    #[tokio::test]
    async fn issuance_requires_an_operator_principal() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "ci-1", "ci", "ci-1")
            .await
            .expect("seed ci");
        assert!(matches!(
            create_approval(&pool, &approval("ci-1"), &challenge()).await,
            Err(IssueError::ForbiddenKind)
        ));
        assert!(matches!(
            create_approval(&pool, &approval("ghost"), &challenge()).await,
            Err(IssueError::UnknownPrincipal)
        ));
    }

    #[tokio::test]
    async fn expired_code_is_refused() {
        let (pool, _guard) = pool().await;
        seed_operator(&pool, "p1").await;
        let mut stale = approval("p1");
        stale.ttl_secs = -1;
        let code = create_approval(&pool, &stale, &challenge())
            .await
            .expect("approve");
        assert!(matches!(
            consume_approval(&pool, "test", &code, VERIFIER).await,
            Err(ConsumeError::Expired)
        ));
    }

    async fn audit_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
            .fetch_one(pool)
            .await
            .expect("count")
    }

    #[tokio::test]
    async fn anonymous_refusals_leave_no_audit_row() {
        let (pool, _guard) = pool().await;
        seed_operator(&pool, "p1").await;
        assert_eq!(audit_count(&pool).await, 0);
        // Unknown codes, bad verifiers, and PKCE mismatches from an
        // unauthenticated caller are refused without touching the trail.
        assert!(matches!(
            consume_approval(&pool, "", "ap_missing", VERIFIER).await,
            Err(ConsumeError::NotFound)
        ));
        assert!(matches!(
            consume_approval(&pool, "", "ap_missing", "short").await,
            Err(ConsumeError::InvalidVerifier)
        ));
        let code = create_approval(&pool, &approval("p1"), &challenge())
            .await
            .expect("approve");
        assert!(matches!(
            consume_approval(
                &pool,
                "",
                &code,
                "wrong-verifier-that-is-long-enough-0123456789"
            )
            .await,
            Err(ConsumeError::VerifierMismatch)
        ));
        assert_eq!(audit_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn attributed_refusals_still_audit() {
        let (pool, _guard) = pool().await;
        seed_operator(&pool, "p1").await;
        assert!(matches!(
            consume_approval(&pool, "test", "ap_missing", VERIFIER).await,
            Err(ConsumeError::NotFound)
        ));
        assert_eq!(audit_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn anonymous_success_audits_to_the_principal() {
        let (pool, _guard) = pool().await;
        seed_operator(&pool, "p1").await;
        let code = create_approval(&pool, &approval("p1"), &challenge())
            .await
            .expect("approve");
        let (meta, _) = consume_approval(&pool, "", &code, VERIFIER)
            .await
            .expect("consume");
        let actor: String = sqlx::query_scalar(
            "SELECT actor_id FROM audit_log WHERE action = 'approval.consume' \
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .expect("row");
        assert_eq!(actor, meta.principal_id);
    }

    #[tokio::test]
    async fn challenge_redemption_returns_the_reservation() {
        let (pool, _guard) = pool().await;
        seed_operator(&pool, "p1").await;
        let code = create_approval(&pool, &approval("p1"), &challenge())
            .await
            .expect("approve");
        let (principal, scopes, resource) =
            consume_approval_for_challenge(&pool, "", &code, &challenge())
                .await
                .expect("redeem");
        assert_eq!(principal, "p1");
        assert_eq!(scopes, vec![Scope::ProjectRead]);
        assert_eq!(
            resource,
            Resource::Project {
                project_id: "proj-a".to_string()
            }
        );
        // Single-use: the same code never redeems twice.
        assert!(matches!(
            consume_approval_for_challenge(&pool, "", &code, &challenge()).await,
            Err(ConsumeError::Consumed)
        ));
    }

    #[tokio::test]
    async fn challenge_redemption_needs_the_exact_challenge() {
        let (pool, _guard) = pool().await;
        seed_operator(&pool, "p1").await;
        let code = create_approval(&pool, &approval("p1"), &challenge())
            .await
            .expect("approve");
        let other = pkce_challenge("another-verifier-that-is-long-enough-0123456789");
        assert!(matches!(
            consume_approval_for_challenge(&pool, "", &code, &other).await,
            Err(ConsumeError::VerifierMismatch)
        ));
        // The failed attempt did not spend the code.
        consume_approval_for_challenge(&pool, "", &code, &challenge())
            .await
            .expect("redeem after mismatch");
    }
}
