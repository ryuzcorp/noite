//! GitHub Actions OIDC trust (stack spec §4.4 Machines).
//!
//! An `instance:admin` registers which repositories may exchange a GitHub
//! ID token for a short-lived bearer (`POST /oauth/token` with the RFC 8693
//! token-exchange grant). Nothing long-lived is stored in GitHub; the
//! runner verifies the ID token itself and mints a grant of at most 1 hour.
//!
//! Trust rules, enforced in this order:
//!
//! 1. The token must be a compact JWT signed `RS256` — `alg` reads exactly
//!    that string before any crypto runs, so `none`/HS256 confusion refuses.
//! 2. `kid` must name a key in the issuer's JWKS (fetched over HTTPS from
//!    the issuer's discovery document and cached: entries older than
//!    [`JWKS_MAX_AGE_SECS`] force a refresh even on a `kid` hit, and an
//!    unknown `kid` triggers one refetch unless the cache was refreshed
//!    within [`JWKS_MIN_REFETCH_SECS`], so a flood of forged kids cannot
//!    turn into a fetch flood. A failed refetch serves the stale cache only
//!    within [`JWKS_STALE_GRACE_SECS`] past max age — then fail closed).
//! 3. Claims are strict: `iss` equals the issuer, `aud` contains the runner
//!    API origin, `exp`/`nbf`/`iat` hold with [`CLOCK_SKEW_SECS`] of skew.
//! 4. A trust policy must match: `repository` is always exact (a direct fork
//!    push never matches — but see the `pull_request_target` warning on
//!    [`validate_new_policy`]), `repository_id` pins renames when set, and
//!    the `ref` / `environment` / `job_workflow_ref` patterns are exact
//!    strings or simple `*` globs (`*` spans `/` too; `**` collapses to `*`).
//! 5. The minted grant carries exactly the policy's scopes on the policy's
//!    resource and expires 1 hour after mint — never more.
//!
//! Every failure below — bad token, unknown repo, pattern miss — reads as
//! one generic `invalid_grant` upstream. The specific [`VerifyError`] stays
//! server-side (fixed-word audit outcomes), so responses never oracle which
//! claim failed.

use sqlx::{SqliteConnection, SqlitePool};

use super::{parse_scopes, scopes_json, Access, Resource, Scope};
use crate::models::{new_id, now_iso};

/// The only OIDC issuer trusted for token exchange: GitHub Actions.
pub const GITHUB_ISSUER: &str = "https://token.actions.githubusercontent.com";
/// RFC 8693 token-exchange grant type accepted on `/oauth/token`.
pub const EXCHANGE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
/// Subject token types accepted: a GitHub ID token (or a plain JWT).
pub const ID_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:id_token";
pub const JWT_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:jwt";
/// Exchanged grants live exactly this long (stack spec §4.4: at most 1 hour).
pub const EXCHANGE_TTL_SECS: i64 = 3600;
/// Clock skew tolerated on `exp`/`nbf`/`iat`.
pub const CLOCK_SKEW_SECS: i64 = 60;
/// Largest `subject_token` accepted: a GitHub ID token is ~1–2 KiB.
pub const MAX_TOKEN_BYTES: usize = 8192;
/// Largest discovery/JWKS document accepted.
pub const MAX_DOC_BYTES: usize = 64 * 1024;
/// Cached JWKS older than this force a refresh even on a `kid` hit: GitHub
/// rotates rarely and announces nothing, so a bound beats "cache forever".
pub const JWKS_MAX_AGE_SECS: i64 = 24 * 3600;
/// Past max age, a failed refetch (issuer outage) still serves the stale
/// cache for this long — then exchanges fail closed with `invalid_grant`
/// until discovery answers again.
pub const JWKS_STALE_GRACE_SECS: i64 = 24 * 3600;
/// An unknown `kid` refetches at most this often, so forged kids cannot
/// drive a fetch flood.
pub const JWKS_MIN_REFETCH_SECS: i64 = 30;

// ---------------------------------------------------------------------------
// Patterns
// ---------------------------------------------------------------------------

/// Validate a `ref`/`environment`/`job_workflow_ref` pattern: 1–256 chars of
/// alphanumerics plus `/_-. :@*`. Empty, overlong, or hostile charsets
/// refuse — a typo must never silently widen a policy.
pub fn valid_pattern(pattern: &str) -> bool {
    if pattern.is_empty() || pattern.len() > 256 {
        return false;
    }
    pattern.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.' | ' ' | ':' | '@' | '*')
    })
}

/// Validate an exact `owner/repo`: two non-empty GitHub name segments
/// (alphanumerics, `-`, `_`, `.`), exactly one `/`. All-dot segments
/// (`.`, `..`) refuse: they are never valid GitHub names and must not reach
/// policy matching or the audit outcome.
pub fn valid_repository(repo: &str) -> bool {
    let (owner, name) = match repo.split_once('/') {
        Some(pair) => pair,
        None => return false,
    };
    if repo.chars().filter(|&c| c == '/').count() != 1 {
        return false;
    }
    let segment = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.len() <= 128
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    segment(owner) && segment(name)
}

/// Simple glob: exact strings match exactly; `*` matches any run (including
/// `/` and the empty run). Consecutive stars collapse. No character classes,
/// no `?` — documented operator surface, nothing more.
pub fn glob_match(pattern: &str, value: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == value;
    }
    let parts: Vec<&str> = pattern.split('*').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }
    let anchored_start = !pattern.starts_with('*');
    let anchored_end = !pattern.ends_with('*');
    let mut rest = value;
    for (i, part) in parts.iter().enumerate() {
        match rest.find(part) {
            Some(0) => rest = &rest[part.len()..],
            Some(at) if i > 0 || !anchored_start => rest = &rest[at + part.len()..],
            _ => return false,
        }
    }
    if anchored_end && !rest.is_empty() {
        return false;
    }
    if anchored_start && !value.starts_with(parts[0]) {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Policies
// ---------------------------------------------------------------------------

/// What `oidc-trust add` stores. `repository` is exact; the three patterns
/// are `None` (unconstrained) or exact-or-glob. `resource` is project or
/// target only — a CI key never earns the instance.
#[derive(Debug, Clone)]
pub struct NewTrustPolicy {
    pub principal_id: String,
    pub label: String,
    pub repository: String,
    pub repository_id: Option<i64>,
    pub ref_pattern: Option<String>,
    pub environment_pattern: Option<String>,
    pub job_workflow_ref_pattern: Option<String>,
    pub scopes: Vec<Scope>,
    pub resource: Resource,
}

/// A stored trust policy row.
#[derive(Debug, Clone, PartialEq)]
pub struct TrustPolicy {
    pub id: String,
    pub principal_id: String,
    pub label: String,
    pub repository: String,
    pub repository_id: Option<i64>,
    pub ref_pattern: Option<String>,
    pub environment_pattern: Option<String>,
    pub job_workflow_ref_pattern: Option<String>,
    pub scopes: Vec<Scope>,
    pub resource: Resource,
    pub created_at: String,
}

type PolicyRow = (
    String,
    String,
    String,
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
);

/// Shape-check a new policy before insert, shared by the admin socket and
/// the API layer: exact repository, pattern charsets, at least one scope,
/// no `instance:admin` (exchange grants mint on a `ci` principal, which can
/// never hold it — same rule as `grant create`), project or target only
/// (never the instance), and at least one of `ref_pattern` /
/// `job_workflow_ref_pattern` (a bare repository binding is too broad:
/// combined with `pull_request_target` below it would hand deploy rights to
/// any fork that opens a PR).
///
/// `pull_request_target` warning: that event runs the *base* repo's workflow
/// at the base ref, so its ID token carries the base repository and ref and
/// matches a policy on them — a fork PR can trigger it. `repository`
/// equality alone does not keep forks out there. Pin `job_workflow_ref` to
/// a workflow file that never executes PR-controlled code (no checkout of
/// the merge ref, no `pull_request_target` with untrusted steps), and prefer
/// `push`-only workflows for deploy policies.
pub fn validate_new_policy(policy: &NewTrustPolicy) -> Result<(), &'static str> {
    if !valid_repository(&policy.repository) {
        return Err("repository must be exact `owner/repo`");
    }
    for pattern in [
        policy.ref_pattern.as_ref(),
        policy.environment_pattern.as_ref(),
        policy.job_workflow_ref_pattern.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if !valid_pattern(pattern) {
            return Err("patterns must be 1-256 chars of alphanumerics plus / _ - . space : @ *");
        }
    }
    if policy.ref_pattern.is_none() && policy.job_workflow_ref_pattern.is_none() {
        return Err(
            "a policy needs --ref or --job-workflow-ref: a bare repository binding is too broad",
        );
    }
    if policy.scopes.is_empty() {
        return Err("a policy needs at least one scope");
    }
    if policy.scopes.contains(&Scope::InstanceAdmin) {
        return Err("instance:admin cannot be delegated to CI");
    }
    if matches!(policy.resource, Resource::Instance) {
        return Err("a policy targets a project or target, never the instance");
    }
    Ok(())
}

fn policy_from_row(row: PolicyRow) -> Option<TrustPolicy> {
    let (
        id,
        principal_id,
        label,
        repository,
        repository_id,
        ref_pattern,
        environment_pattern,
        job_workflow_ref_pattern,
        scopes_json,
        resource_type,
        project_id,
        target_id,
        created_at,
    ) = row;
    Some(TrustPolicy {
        id,
        principal_id,
        label,
        repository,
        repository_id,
        ref_pattern,
        environment_pattern,
        job_workflow_ref_pattern,
        scopes: parse_scopes(&scopes_json),
        resource: Resource::read(&resource_type, project_id, target_id)?,
        created_at,
    })
}

/// Every policy scope must be held on the policy resource: the ceiling that
/// keeps an admin from delegating what they do not hold. (`instance:admin`
/// in a policy refuses separately: CI keys never hold it.)
pub fn scopes_within_held(scopes: &[Scope], resource: &Resource, held: &[Access]) -> bool {
    let (_, project_id, target_id) = resource.parts();
    scopes
        .iter()
        .all(|scope| held.iter().any(|a| a.allows(*scope, project_id, target_id)))
}

/// Find the `ci` principal for this repository, or mint one. Policies for
/// one repo share it; it is never auto-deleted (its grants outlive policy
/// edits, and the operator disables it explicitly).
pub async fn ensure_ci_principal(
    conn: &mut SqliteConnection,
    repository: &str,
) -> Result<String, sqlx::Error> {
    let display = format!("gha:{repository}");
    if let Some(id) = sqlx::query_scalar::<_, String>(
        "SELECT id FROM principal WHERE kind = 'ci' AND display = ? AND disabled_at IS NULL",
    )
    .bind(&display)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(id);
    }
    let id = new_id();
    super::create_principal(&mut *conn, &id, "ci", &display).await?;
    Ok(id)
}

/// Insert a validated policy. Validation (repository shape, pattern
/// charset, non-empty scopes, no `instance:admin`, project/target only) is
/// the caller's: both the socket and API layers check before reaching here.
pub async fn create_policy(
    conn: &mut SqliteConnection,
    policy: &NewTrustPolicy,
) -> Result<TrustPolicy, sqlx::Error> {
    let id = new_id();
    let now = now_iso();
    let (resource_type, project_id, target_id) = policy.resource.parts();
    sqlx::query(
        "INSERT INTO oidc_trust (id, principal_id, label, repository, repository_id, ref_pattern, environment_pattern, job_workflow_ref_pattern, scopes, resource_type, project_id, target_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&policy.principal_id)
    .bind(&policy.label)
    .bind(&policy.repository)
    .bind(policy.repository_id)
    .bind(&policy.ref_pattern)
    .bind(&policy.environment_pattern)
    .bind(&policy.job_workflow_ref_pattern)
    .bind(scopes_json(&policy.scopes))
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    Ok(TrustPolicy {
        id,
        principal_id: policy.principal_id.clone(),
        label: policy.label.clone(),
        repository: policy.repository.clone(),
        repository_id: policy.repository_id,
        ref_pattern: policy.ref_pattern.clone(),
        environment_pattern: policy.environment_pattern.clone(),
        job_workflow_ref_pattern: policy.job_workflow_ref_pattern.clone(),
        scopes: policy.scopes.clone(),
        resource: policy.resource.clone(),
        created_at: now,
    })
}

pub async fn list_policies(pool: &SqlitePool) -> Result<Vec<TrustPolicy>, sqlx::Error> {
    let rows: Vec<PolicyRow> = sqlx::query_as(
        "SELECT id, principal_id, label, repository, repository_id, ref_pattern, environment_pattern, job_workflow_ref_pattern, scopes, resource_type, project_id, target_id, created_at FROM oidc_trust ORDER BY created_at DESC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().filter_map(policy_from_row).collect())
}

pub async fn policies_for_repository(
    pool: &SqlitePool,
    repository: &str,
) -> Result<Vec<TrustPolicy>, sqlx::Error> {
    let rows: Vec<PolicyRow> = sqlx::query_as(
        "SELECT id, principal_id, label, repository, repository_id, ref_pattern, environment_pattern, job_workflow_ref_pattern, scopes, resource_type, project_id, target_id, created_at FROM oidc_trust WHERE repository = ? ORDER BY created_at DESC",
    )
    .bind(repository)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().filter_map(policy_from_row).collect())
}

/// Delete a policy: in-flight exchanges holding the row already matched
/// still mint (they verified against it); new exchanges resolve zero rows
/// and read as `invalid_grant`. Returns whether a row was deleted.
pub async fn delete_policy(conn: &mut SqliteConnection, id: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM oidc_trust WHERE id = ?")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(result.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Verified claims + policy matching
// ---------------------------------------------------------------------------

/// The GitHub ID-token claims a policy matches on. `repository` is required
/// for any match; the rest constrain only when the policy sets them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GhClaims {
    pub repository: String,
    pub repository_id: Option<i64>,
    pub git_ref: Option<String>,
    pub environment: Option<String>,
    pub job_workflow_ref: Option<String>,
    pub sha: Option<String>,
}

/// First policy the claims satisfy, newest first. `repository` is exact and
/// `repository_id` must equal when the policy pins it; each set pattern must
/// glob-match a present claim (a missing claim never satisfies a set
/// pattern — an unconstrained token cannot slip through a constrained
/// policy).
pub fn match_policy<'a>(policies: &'a [TrustPolicy], claims: &GhClaims) -> Option<&'a TrustPolicy> {
    policies.iter().find(|p| {
        if p.repository != claims.repository {
            return false;
        }
        if let Some(pinned) = p.repository_id {
            if claims.repository_id != Some(pinned) {
                return false;
            }
        }
        if let Some(pattern) = &p.ref_pattern {
            match &claims.git_ref {
                Some(git_ref) if glob_match(pattern, git_ref) => {}
                _ => return false,
            }
        }
        if let Some(pattern) = &p.environment_pattern {
            match &claims.environment {
                Some(env) if glob_match(pattern, env) => {}
                _ => return false,
            }
        }
        if let Some(pattern) = &p.job_workflow_ref_pattern {
            match &claims.job_workflow_ref {
                Some(jw) if glob_match(pattern, jw) => {}
                _ => return false,
            }
        }
        true
    })
}

// ---------------------------------------------------------------------------
// Token verification (RS256 only)
// ---------------------------------------------------------------------------

/// Why a subject token refused. All variants map to one generic
/// `invalid_grant` upstream — the enum exists for server-side fixed-word
/// audits and tests, never for responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyError {
    Malformed,
    BadAlg,
    UnknownKid,
    BadSignature,
    Expired,
    NotYetValid,
    BadAudience,
    BadIssuer,
}

/// One RSA verification key from a JWKS document.
#[derive(Debug, Clone, PartialEq)]
pub struct JwkKey {
    pub kid: String,
    pub n: Vec<u8>,
    pub e: Vec<u8>,
}

/// A parsed JWKS document: the RSA keys only, everything else ignored.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JwksDoc {
    pub keys: Vec<JwkKey>,
}

impl JwksDoc {
    pub fn find(&self, kid: &str) -> Option<&JwkKey> {
        self.keys.iter().find(|k| k.kid == kid)
    }
}

fn b64url_decode(input: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(input)
        .ok()
}

/// Parse a JWKS document: keep RSA keys with usable `kid`/`n`/`e`, skip the
/// rest. Moduli outside 2048–4096 bits refuse (GitHub serves 2048; a tiny
/// modulus is a forgery or a broken fixture).
pub fn parse_jwks(value: &serde_json::Value) -> Option<JwksDoc> {
    let keys = value.get("keys")?.as_array()?;
    let mut doc = JwksDoc::default();
    for key in keys {
        if key.get("kty")?.as_str()? != "RSA" {
            continue;
        }
        let kid = key.get("kid")?.as_str()?;
        if kid.is_empty() || kid.len() > 256 {
            continue;
        }
        let n = b64url_decode(key.get("n")?.as_str()?)?;
        let e = b64url_decode(key.get("e")?.as_str()?)?;
        if n.len() < 256 || n.len() > 512 || e.is_empty() || e.len() > 8 {
            continue;
        }
        doc.keys.push(JwkKey {
            kid: kid.to_string(),
            n,
            e,
        });
    }
    if doc.keys.is_empty() {
        return None;
    }
    Some(doc)
}

/// The `kid` a token names, without verifying anything. `None` means the
/// token is not even shaped like a JWT — the JWKS is never consulted.
pub fn peek_kid(token: &str) -> Option<String> {
    let mut parts = token.split('.');
    let header_b64 = parts.next()?;
    if parts.next().is_none() || parts.next().is_none() || parts.next().is_some() {
        return None;
    }
    let header_bytes = b64url_decode(header_b64)?;
    let header: serde_json::Value = serde_json::from_slice(&header_bytes).ok()?;
    let kid = header.get("kid")?.as_str()?;
    if kid.is_empty() || kid.len() > 256 {
        return None;
    }
    Some(kid.to_string())
}

fn der_integer(content: &[u8]) -> Vec<u8> {
    let mut bytes: &[u8] = content;
    while bytes.len() > 1 && bytes[0] == 0 {
        bytes = &bytes[1..];
    }
    let mut out = vec![0x02];
    let mut body = bytes.to_vec();
    if body.first().is_some_and(|b| b & 0x80 != 0) {
        body.insert(0, 0);
    }
    push_der_len(&mut out, body.len());
    out.extend_from_slice(&body);
    out
}

fn push_der_len(out: &mut Vec<u8>, len: usize) {
    if len < 128 {
        out.push(len as u8);
    } else {
        let mut be = (len as u64).to_be_bytes().to_vec();
        while be.len() > 1 && be[0] == 0 {
            be.remove(0);
        }
        out.push(0x80 | be.len() as u8);
        out.extend_from_slice(&be);
    }
}

/// PKCS#1 RSAPublicKey DER: `SEQUENCE { INTEGER n, INTEGER e }` — the form
/// ring's RSA verify parses.
fn pkcs1_der(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut body = der_integer(n);
    body.extend_from_slice(&der_integer(e));
    let mut out = vec![0x30];
    push_der_len(&mut out, body.len());
    out.extend_from_slice(&body);
    out
}

fn rsa_verify(n: &[u8], e: &[u8], message: &[u8], signature: &[u8]) -> bool {
    use ring::signature::{UnparsedPublicKey, RSA_PKCS1_2048_8192_SHA256};
    let key = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pkcs1_der(n, e));
    key.verify(message, signature).is_ok()
}

fn claim_i64(value: Option<&serde_json::Value>) -> Option<i64> {
    match value {
        Some(serde_json::Value::Number(n)) => n.as_i64(),
        Some(serde_json::Value::String(s)) => s.parse::<i64>().ok(),
        _ => None,
    }
}

/// Verify a subject token against a JWKS document: exact `RS256`, known
/// `kid`, signature over the raw signing input, then strict claims —
/// `iss` equals the issuer, `aud` contains the expected audience
/// (string or array form), `exp` required, `nbf`/`iat` honored when
/// present, all with [`CLOCK_SKEW_SECS`] of skew.
pub fn verify_token(
    token: &str,
    expected_aud: &str,
    expected_iss: &str,
    jwks: &JwksDoc,
    now_unix: i64,
) -> Result<GhClaims, VerifyError> {
    if token.len() > MAX_TOKEN_BYTES || token.is_empty() {
        return Err(VerifyError::Malformed);
    }
    let mut parts = token.split('.');
    let (header_b64, payload_b64, sig_b64) = match (parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(p), Some(s)) if parts.next().is_none() => (h, p, s),
        _ => return Err(VerifyError::Malformed),
    };
    let header_bytes = b64url_decode(header_b64).ok_or(VerifyError::Malformed)?;
    let header: serde_json::Value =
        serde_json::from_slice(&header_bytes).map_err(|_| VerifyError::Malformed)?;
    if header.get("alg").and_then(|a| a.as_str()) != Some("RS256") {
        return Err(VerifyError::BadAlg);
    }
    let kid = header
        .get("kid")
        .and_then(|k| k.as_str())
        .filter(|k| !k.is_empty() && k.len() <= 256)
        .ok_or(VerifyError::UnknownKid)?;
    let key = jwks.find(kid).ok_or(VerifyError::UnknownKid)?;
    let signature = b64url_decode(sig_b64).ok_or(VerifyError::Malformed)?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    if !rsa_verify(&key.n, &key.e, signing_input.as_bytes(), &signature) {
        return Err(VerifyError::BadSignature);
    }
    let payload_bytes = b64url_decode(payload_b64).ok_or(VerifyError::Malformed)?;
    let payload: serde_json::Value =
        serde_json::from_slice(&payload_bytes).map_err(|_| VerifyError::Malformed)?;

    if payload.get("iss").and_then(|i| i.as_str()) != Some(expected_iss) {
        return Err(VerifyError::BadIssuer);
    }
    let aud_ok = match payload.get("aud") {
        Some(serde_json::Value::String(aud)) => aud == expected_aud,
        Some(serde_json::Value::Array(list)) => {
            list.iter().any(|a| a.as_str() == Some(expected_aud))
        }
        _ => false,
    };
    if !aud_ok {
        return Err(VerifyError::BadAudience);
    }
    let exp = claim_i64(payload.get("exp")).ok_or(VerifyError::Malformed)?;
    if now_unix > exp + CLOCK_SKEW_SECS {
        return Err(VerifyError::Expired);
    }
    if let Some(nbf) = claim_i64(payload.get("nbf")) {
        if now_unix + CLOCK_SKEW_SECS < nbf {
            return Err(VerifyError::NotYetValid);
        }
    }
    if let Some(iat) = claim_i64(payload.get("iat")) {
        if iat > now_unix + CLOCK_SKEW_SECS {
            return Err(VerifyError::NotYetValid);
        }
    }

    let repository = payload
        .get("repository")
        .and_then(|r| r.as_str())
        .filter(|r| valid_repository(r))
        .ok_or(VerifyError::Malformed)?
        .to_string();
    let opt_str = |name: &str| {
        payload
            .get(name)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty() && s.len() <= 512)
            .map(str::to_string)
    };
    Ok(GhClaims {
        repository,
        repository_id: claim_i64(payload.get("repository_id")),
        git_ref: opt_str("ref"),
        environment: opt_str("environment"),
        job_workflow_ref: opt_str("job_workflow_ref"),
        sha: opt_str("sha"),
    })
}

// ---------------------------------------------------------------------------
// JWKS discovery + cache
// ---------------------------------------------------------------------------

/// Why the JWKS for an issuer is unusable. Both read as `invalid_grant`
/// upstream; the distinction only decides whether a stale cache may serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JwksError {
    UnknownKid,
    Unavailable,
}

/// Split `scheme://authority…` into its scheme and authority (`host` or
/// `host:port`, brackets kept on IPv6). No URL crate in the tree, and the
/// pin below compares the whole authority — a `jwks_uri` on a different
/// port is a different server, not the issuer.
fn split_scheme_authority(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if scheme.is_empty() || authority.is_empty() {
        return None;
    }
    Some((scheme, authority))
}

/// The host inside an authority: `example.com:8443` → `example.com`,
/// `[::1]:8080` → `::1`. Bare unbracketed IPv6 refuses (`None`): without
/// brackets the colons are ambiguous and the issuer is never written that
/// way.
fn authority_host(authority: &str) -> Option<&str> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, _) = rest.split_once(']')?;
        return Some(host);
    }
    if authority.chars().filter(|&c| c == ':').count() == 1 {
        Some(authority.split_once(':').map(|(host, _)| host)?)
    } else if authority.contains(':') {
        None
    } else {
        Some(authority)
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// https always; http only for loopback test issuers. Anything else
/// (including userinfo-bearing or schemeless URLs) refuses.
fn issuer_is_fetchable(issuer: &str) -> bool {
    if issuer.contains('@') {
        return false;
    }
    match split_scheme_authority(issuer) {
        Some(("https", _)) => true,
        Some(("http", authority)) => authority_host(authority).is_some_and(is_loopback_host),
        _ => false,
    }
}

fn http_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .ok()
}

async fn get_json(client: &reqwest::Client, url: &str) -> Option<serde_json::Value> {
    let res = client
        .get(url)
        .header("accept", "application/json")
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let bytes = res.bytes().await.ok()?;
    if bytes.len() > MAX_DOC_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes.to_vec()).ok()?;
    serde_json::from_str::<serde_json::Value>(&text).ok()
}

/// Fetch the JWKS for an issuer via its discovery document. The `jwks_uri`
/// must share the issuer's scheme and full authority (host *and* port) —
/// discovery pointing at a foreign or port-shifted host refuses instead of
/// following it.
pub async fn fetch_jwks_for_issuer(issuer: &str) -> Option<JwksDoc> {
    if !issuer_is_fetchable(issuer) {
        return None;
    }
    let (scheme, authority) = split_scheme_authority(issuer)?;
    let client = http_client()?;
    let discovery_url = format!("{issuer}/.well-known/openid-configuration");
    let discovery = get_json(&client, &discovery_url).await?;
    let jwks_uri = discovery.get("jwks_uri")?.as_str()?;
    let (jwks_scheme, jwks_authority) = split_scheme_authority(jwks_uri)?;
    if jwks_scheme != scheme || jwks_authority != authority || jwks_uri.contains('@') {
        return None;
    }
    let document = get_json(&client, jwks_uri).await?;
    parse_jwks(&document)
}

fn parse_stored(document: &str) -> Option<JwksDoc> {
    let value: serde_json::Value = serde_json::from_str(document).ok()?;
    parse_jwks(&value)
}

async fn load_cached(
    pool: &SqlitePool,
    issuer: &str,
) -> Result<Option<(JwksDoc, i64)>, sqlx::Error> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT document, fetched_at FROM oidc_jwks_cache WHERE issuer = ?")
            .bind(issuer)
            .fetch_optional(pool)
            .await?;
    let Some((document, fetched_at)) = row else {
        return Ok(None);
    };
    let Some(doc) = parse_stored(&document) else {
        return Ok(None);
    };
    let fetched_unix = crate::models::parse_time(&fetched_at)
        .map(|t| t.timestamp())
        .unwrap_or(0);
    Ok(Some((doc, fetched_unix)))
}

async fn store_jwks(pool: &SqlitePool, issuer: &str, document: &serde_json::Value) {
    let now = now_iso();
    let text = document.to_string();
    let _ = sqlx::query(
        "INSERT INTO oidc_jwks_cache (issuer, document, fetched_at) VALUES (?, ?, ?) ON CONFLICT (issuer) DO UPDATE SET document = excluded.document, fetched_at = excluded.fetched_at",
    )
    .bind(issuer)
    .bind(&text)
    .bind(&now)
    .execute(pool)
    .await;
}

/// The JWKS holding `kid`, with bounded staleness: a cache hit younger than
/// [`JWKS_MAX_AGE_SECS`] returns immediately; an older hit or an unknown
/// `kid` refetches once (an unknown `kid` on a cache refreshed within
/// [`JWKS_MIN_REFETCH_SECS`] refuses without fetching, so forged kids
/// cannot drive a fetch flood). A failed refetch serves the stale cache
/// only within [`JWKS_STALE_GRACE_SECS`] past max age — an outage older
/// than that fails closed ([`JwksError::Unavailable`]), and a `kid` no
/// live-or-graced document holds reads as [`JwksError::UnknownKid`].
pub async fn jwks_for_kid(
    pool: &SqlitePool,
    issuer: &str,
    kid: &str,
    now_unix: i64,
) -> Result<JwksDoc, JwksError> {
    let cached = load_cached(pool, issuer)
        .await
        .map_err(|_| JwksError::Unavailable)?;
    let age = |fetched_unix: i64| now_unix - fetched_unix;
    if let Some((doc, fetched_unix)) = cached.as_ref() {
        let hit = doc.find(kid).is_some();
        if hit && age(*fetched_unix) <= JWKS_MAX_AGE_SECS {
            return Ok(doc.clone());
        }
        if age(*fetched_unix) < JWKS_MIN_REFETCH_SECS {
            // Fresh cache (a hit past max age is impossible here: max age
            // dwarfs the refetch window): the key just is not there.
            return Err(JwksError::UnknownKid);
        }
    }
    match fetch_jwks_for_issuer(issuer).await {
        Some(doc) => {
            if let Ok(value) = serde_json::to_value(jwks_to_json(&doc)) {
                store_jwks(pool, issuer, &value).await;
            }
            if doc.find(kid).is_some() {
                Ok(doc)
            } else {
                Err(JwksError::UnknownKid)
            }
        }
        None => {
            if let Some((doc, fetched_unix)) = cached {
                if doc.find(kid).is_some()
                    && age(fetched_unix) <= JWKS_MAX_AGE_SECS + JWKS_STALE_GRACE_SECS
                {
                    return Ok(doc);
                }
            }
            Err(JwksError::Unavailable)
        }
    }
}

/// Re-encode a parsed JWKS for the cache row (keys only — the form
/// [`parse_jwks`] consumes, so a stored row always re-parses).
fn jwks_to_json(doc: &JwksDoc) -> serde_json::Value {
    use base64::Engine;
    let keys: Vec<serde_json::Value> = doc
        .keys
        .iter()
        .map(|k| {
            serde_json::json!({
                "kty": "RSA",
                "kid": k.kid,
                "n": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&k.n),
                "e": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&k.e),
            })
        })
        .collect();
    serde_json::json!({ "keys": keys })
}

/// The full verify-then-match pipeline the token endpoint runs: peek the
/// `kid`, resolve the JWKS (refreshing once on rotation), verify the token
/// against the audience and issuer, then match a policy on the verified
/// claims. `Err(())` covers every failure — unknown kid, bad signature,
/// expired or mis-audienced token, no policy — so callers cannot
/// distinguish them and responses never oracle which check failed. The
/// caller mints (plus audits) in its own transaction.
pub async fn run_exchange(
    pool: &SqlitePool,
    issuer: &str,
    audience: &str,
    token: &str,
    now_unix: i64,
) -> Result<(TrustPolicy, GhClaims), ()> {
    if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
        return Err(());
    }
    let kid = peek_kid(token).ok_or(())?;
    let jwks = jwks_for_kid(pool, issuer, &kid, now_unix)
        .await
        .map_err(|_| ())?;
    let claims = verify_token(token, audience, issuer, &jwks, now_unix).map_err(|_| ())?;
    let policies = policies_for_repository(pool, &claims.repository)
        .await
        .map_err(|_| ())?;
    let policy = match_policy(&policies, &claims).cloned().ok_or(())?;
    Ok((policy, claims))
}

/// Mint the exchange grant: exactly the policy's scopes on the policy's
/// resource, expiring [`EXCHANGE_TTL_SECS`] after mint. Takes any executor
/// so the handler commits the grant and its audit row in one transaction.
pub async fn mint_exchange_grant<'e, E>(
    executor: E,
    policy: &TrustPolicy,
) -> Result<(super::grants::GrantMeta, String), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(EXCHANGE_TTL_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let label = format!("gha {}", policy.repository);
    let label = label.chars().take(128).collect::<String>();
    super::grants::create_grant_with_origin(
        executor,
        &super::NewGrant {
            principal_id: policy.principal_id.clone(),
            label,
            scopes: policy.scopes.clone(),
            resource: policy.resource.clone(),
            expires_at: Some(expires_at),
        },
        "oidc",
    )
    .await
}

/// The audit outcome for a minted exchange grant: the verified claims, with
/// a tight charset so a hostile (but signature-valid — i.e. GitHub-issued)
/// value cannot smuggle log breaks or JSON in.
pub fn audit_outcome_for(claims: &GhClaims) -> String {
    fn clean(value: &str) -> String {
        value
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.' | ':' | '@'))
            .take(128)
            .collect()
    }
    let mut outcome = format!("ok repo={} ", clean(&claims.repository));
    if let Some(git_ref) = &claims.git_ref {
        outcome.push_str(&format!("ref={} ", clean(git_ref)));
    }
    if let Some(sha) = &claims.sha {
        outcome.push_str(&format!("sha={} ", clean(sha)));
    }
    outcome.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority-oidc");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    fn policy(repository: &str) -> TrustPolicy {
        TrustPolicy {
            id: "policy-1".to_string(),
            principal_id: "ci-1".to_string(),
            label: String::new(),
            repository: repository.to_string(),
            repository_id: None,
            ref_pattern: None,
            environment_pattern: None,
            job_workflow_ref_pattern: None,
            scopes: vec![Scope::ProjectDeploy],
            resource: Resource::Project {
                project_id: "app".to_string(),
            },
            created_at: now_iso(),
        }
    }

    fn claims(repository: &str) -> GhClaims {
        GhClaims {
            repository: repository.to_string(),
            repository_id: Some(42),
            git_ref: Some("refs/heads/main".to_string()),
            environment: Some("production".to_string()),
            job_workflow_ref: Some("o/r/.github/workflows/ci.yml@refs/heads/main".to_string()),
            sha: Some("abc123".to_string()),
        }
    }

    #[test]
    fn glob_exact_and_star() {
        assert!(glob_match("refs/heads/main", "refs/heads/main"));
        assert!(!glob_match("refs/heads/main", "refs/heads/other"));
        assert!(glob_match("*", "anything/at/all"));
        assert!(glob_match("refs/heads/*", "refs/heads/main"));
        assert!(!glob_match("refs/heads/*", "refs/tags/v1"));
        assert!(glob_match("*/main", "refs/heads/main"));
        assert!(!glob_match("release-*", "refs/heads/main"));
        assert!(glob_match(
            "o/r/.github/workflows/*@refs/heads/main",
            "o/r/.github/workflows/ci.yml@refs/heads/main"
        ));
        assert!(!glob_match(
            "o/r/.github/workflows/*@refs/heads/main",
            "o/r/.github/workflows/ci.yml@refs/tags/v1"
        ));
    }

    #[test]
    fn repository_shape() {
        assert!(valid_repository("ryuzcorp/noite"));
        assert!(valid_repository("o/r-1_2.3"));
        assert!(!valid_repository("no-slash"));
        assert!(!valid_repository("a/b/c"));
        assert!(!valid_repository("/b"));
        assert!(!valid_repository("a/"));
        assert!(!valid_repository("a/b$c"));
        assert!(!valid_repository("./r"));
        assert!(!valid_repository("o/.."));
        assert!(!valid_pattern(""));
        assert!(valid_pattern("refs/heads/*"));
        assert!(!valid_pattern("has\ttab"));
    }

    #[test]
    fn policy_match_exact_repo_plus_patterns() {
        let matched =
            |p: &TrustPolicy| match_policy(std::slice::from_ref(p), &claims("o/r")).is_some();
        assert!(matched(&policy("o/r")));
        // Forks never match: exact repository equality.
        assert!(!matched(&policy("o/other")));
        // A pinned repo id must equal.
        let mut pinned = policy("o/r");
        pinned.repository_id = Some(42);
        assert!(matched(&pinned));
        pinned.repository_id = Some(7);
        assert!(!matched(&pinned));
        // A set pattern needs a present, matching claim.
        let mut refd = policy("o/r");
        refd.ref_pattern = Some("refs/heads/*".to_string());
        assert!(matched(&refd));
        refd.ref_pattern = Some("refs/tags/*".to_string());
        assert!(!matched(&refd));
        let mut env = policy("o/r");
        env.environment_pattern = Some("production".to_string());
        assert!(matched(&env));
        // Missing claim never satisfies a set pattern.
        let mut bare = claims("o/r");
        bare.environment = None;
        assert!(match_policy(std::slice::from_ref(&env), &bare).is_none());
    }

    #[test]
    fn ceiling_checks_every_scope() {
        let resource = Resource::Project {
            project_id: "app".to_string(),
        };
        let held = vec![Access {
            grant_id: "g".to_string(),
            principal_id: "admin".to_string(),
            scopes: vec![Scope::ProjectDeploy, Scope::ProjectRead],
            resource: resource.clone(),
            expires_at: None,
        }];
        assert!(scopes_within_held(
            &[Scope::ProjectDeploy],
            &resource,
            &held
        ));
        assert!(!scopes_within_held(
            &[Scope::ProjectDataWrite],
            &resource,
            &held
        ));
        // Vacuous truth: an empty scope set sits inside anything. The API
        // and socket layers reject empty sets via `validate_new_policy`;
        // the ceiling only compares non-empty requests.
        assert!(scopes_within_held(&[], &resource, &[]));
    }

    #[tokio::test]
    async fn policy_crud_round_trip() {
        let (pool, _guard) = pool().await;
        let mut conn = pool.acquire().await.expect("acquire");
        let principal = ensure_ci_principal(&mut conn, "o/r")
            .await
            .expect("principal");
        assert_eq!(
            principal,
            ensure_ci_principal(&mut conn, "o/r").await.expect("stable")
        );
        let created = create_policy(
            &mut conn,
            &NewTrustPolicy {
                principal_id: principal.clone(),
                label: "ci".to_string(),
                repository: "o/r".to_string(),
                repository_id: Some(42),
                ref_pattern: Some("refs/heads/*".to_string()),
                environment_pattern: None,
                job_workflow_ref_pattern: None,
                scopes: vec![Scope::ProjectDeploy],
                resource: Resource::Project {
                    project_id: "app".to_string(),
                },
            },
        )
        .await
        .expect("create");
        let listed = list_policies(&pool).await.expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0], created);
        let by_repo = policies_for_repository(&pool, "o/r")
            .await
            .expect("by repo");
        assert_eq!(by_repo.len(), 1);
        assert!(policies_for_repository(&pool, "o/other")
            .await
            .expect("miss")
            .is_empty());
        assert!(delete_policy(&mut conn, &created.id).await.expect("delete"));
        assert!(!delete_policy(&mut conn, &created.id).await.expect("repeat"));
        assert!(list_policies(&pool).await.expect("empty").is_empty());
    }
}

/// Test-only RS256 signer + local OIDC issuer: `ring` signs (it just cannot
/// generate keys), so the committed PKCS#8 fixture signs without a new
/// dependency — the same precedent as the WebAuthn RSA test key. The local
/// issuer serves discovery + JWKS over loopback HTTP, which
/// [`issuer_is_fetchable`] allows only for loopback hosts.
#[cfg(test)]
pub(crate) mod testkeys {
    use super::{parse_jwks, JwksDoc};

    const PKCS8_DER: &[u8] = include_bytes!("testdata/oidc-test-rsa.pkcs8.der");
    const JWKS_JSON: &str = include_str!("testdata/oidc-test-jwks.json");

    fn b64url(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    pub fn jwks_value() -> serde_json::Value {
        serde_json::from_str(JWKS_JSON).expect("fixture jwks parses")
    }

    pub fn jwks_doc() -> JwksDoc {
        parse_jwks(&jwks_value()).expect("fixture jwks holds a key")
    }

    /// RS256 over the signing input with the fixture key.
    pub fn sign(signing_input: &str) -> Vec<u8> {
        use ring::rand::SystemRandom;
        let pair = ring::signature::RsaKeyPair::from_pkcs8(PKCS8_DER).expect("fixture key parses");
        let mut sig = vec![0u8; pair.public().modulus_len()];
        pair.sign(
            &ring::signature::RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            signing_input.as_bytes(),
            &mut sig,
        )
        .expect("rsa sign");
        sig
    }

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    /// A token with the standard GitHub-shaped claims. The `payload`
    /// overlay rewrites claims (`null` deletes one); `header` replaces the
    /// header outright for alg-confusion cases.
    pub fn mint(
        issuer: &str,
        aud: &str,
        header: Option<serde_json::Value>,
        payload: Option<serde_json::Value>,
    ) -> String {
        let mut claims = serde_json::json!({
            "iss": issuer,
            "aud": aud,
            "exp": now() + 300,
            "nbf": now() - 10,
            "iat": now(),
            "repository": "o/r",
            "repository_id": 42,
            "ref": "refs/heads/main",
            "environment": "production",
            "job_workflow_ref": "o/r/.github/workflows/ci.yml@refs/heads/main",
            "sha": "abc123def456",
        });
        if let Some(extra) = payload {
            for (k, v) in extra.as_object().expect("payload object") {
                if v.is_null() {
                    claims.as_object_mut().expect("claims").remove(k);
                } else {
                    claims[k] = v.clone();
                }
            }
        }
        let head = header
            .unwrap_or_else(|| serde_json::json!({"alg": "RS256", "typ": "JWT", "kid": "test-1"}));
        attach(&parts(&head, &claims), &sign(&parts(&head, &claims)))
    }

    /// The unsigned `header.payload` prefix: negative tests attach their own
    /// (`none`, HS256-confusion, tampered) suffixes.
    pub fn parts(header: &serde_json::Value, payload: &serde_json::Value) -> String {
        format!(
            "{}.{}",
            b64url(header.to_string().as_bytes()),
            b64url(payload.to_string().as_bytes())
        )
    }

    /// Attach a raw signature suffix to a signing input.
    pub fn attach(signing_input: &str, sig: &[u8]) -> String {
        format!("{signing_input}.{}", b64url(sig))
    }

    /// Serve discovery + `jwks` on loopback HTTP; returns the issuer URL.
    /// The discovery document points at this server's `/jwks`. The task
    /// lives until the test runtime shuts down, like the S3 stub.
    pub async fn spawn_issuer(jwks: serde_json::Value) -> String {
        spawn_issuer_with(jwks).await.url
    }

    /// A local issuer whose served JWKS and `/jwks` hit count stay
    /// observable: rotation tests swap [`TestIssuer::jwks`], the rate-limit
    /// test reads [`TestIssuer::jwks_hits`].
    pub struct TestIssuer {
        pub url: String,
        pub jwks: std::sync::Arc<tokio::sync::RwLock<serde_json::Value>>,
        pub jwks_hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        handle: Option<tokio::task::JoinHandle<()>>,
    }

    impl TestIssuer {
        /// Stop the server: the issuer URL goes dark while the runner's
        /// cache rows survive — the outage path.
        pub fn kill(&mut self) {
            if let Some(handle) = self.handle.take() {
                handle.abort();
            }
        }
    }

    pub async fn spawn_issuer_with(initial: serde_json::Value) -> TestIssuer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let url = format!(
            "http://127.0.0.1:{}",
            listener.local_addr().expect("addr").port()
        );
        let jwks = std::sync::Arc::new(tokio::sync::RwLock::new(initial));
        let jwks_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let discovery_url = url.clone();
        let serve_jwks = jwks.clone();
        let count_hits = jwks_hits.clone();
        let app = axum::Router::new()
            .route(
                "/.well-known/openid-configuration",
                axum::routing::get(move || {
                    let issuer = discovery_url.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "issuer": issuer,
                            "jwks_uri": format!("{issuer}/jwks"),
                        }))
                    }
                }),
            )
            .route(
                "/jwks",
                axum::routing::get(move || {
                    let jwks = serve_jwks.clone();
                    let hits = count_hits.clone();
                    async move {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(jwks.read().await.clone())
                    }
                }),
            );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        TestIssuer {
            url,
            jwks,
            jwks_hits,
            handle: Some(handle),
        }
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::testkeys as tk;
    use super::*;
    use crate::db::connect;

    const AUD: &str = "https://api.example.test";

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority-oidc-exchange");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    fn verify(token: &str, iss: &str, aud: &str, now: i64) -> Result<GhClaims, VerifyError> {
        verify_token(token, aud, iss, &tk::jwks_doc(), now)
    }

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    #[test]
    fn valid_token_verifies_with_all_claims() {
        let iss = "https://token.actions.githubusercontent.com";
        let token = tk::mint(iss, AUD, None, None);
        let claims = verify(&token, iss, AUD, now()).expect("valid");
        assert_eq!(claims.repository, "o/r");
        assert_eq!(claims.repository_id, Some(42));
        assert_eq!(claims.git_ref.as_deref(), Some("refs/heads/main"));
        assert_eq!(claims.environment.as_deref(), Some("production"));
        assert_eq!(
            claims.job_workflow_ref.as_deref(),
            Some("o/r/.github/workflows/ci.yml@refs/heads/main")
        );
        assert_eq!(claims.sha.as_deref(), Some("abc123def456"));
    }

    #[test]
    fn expired_token_refuses() {
        let iss = "https://token.actions.githubusercontent.com";
        let token = tk::mint(
            iss,
            AUD,
            None,
            Some(serde_json::json!({"exp": now() - 600})),
        );
        assert_eq!(verify(&token, iss, AUD, now()), Err(VerifyError::Expired));
        // Nanosecond-fresh expiry still verifies: only past-skew refuses.
        let fresh = tk::mint(iss, AUD, None, Some(serde_json::json!({"exp": now() + 5})));
        assert!(verify(&fresh, iss, AUD, now()).is_ok());
    }

    #[test]
    fn audience_must_contain_runner_origin() {
        let iss = "https://token.actions.githubusercontent.com";
        assert_eq!(
            verify(
                &tk::mint(iss, "https://api.evil.test", None, None),
                iss,
                AUD,
                now()
            ),
            Err(VerifyError::BadAudience)
        );
        assert_eq!(
            verify(
                &tk::mint(iss, AUD, None, Some(serde_json::json!({"aud": null}))),
                iss,
                AUD,
                now()
            ),
            Err(VerifyError::BadAudience)
        );
        // Array form: containment, not equality.
        let listed = tk::mint(
            iss,
            AUD,
            None,
            Some(serde_json::json!({"aud": ["https://other.test", AUD]})),
        );
        assert!(verify(&listed, iss, AUD, now()).is_ok());
        let missing = tk::mint(
            iss,
            AUD,
            None,
            Some(serde_json::json!({"aud": ["https://other.test"]})),
        );
        assert_eq!(
            verify(&missing, iss, AUD, now()),
            Err(VerifyError::BadAudience)
        );
    }

    #[test]
    fn wrong_issuer_refuses() {
        let token = tk::mint("https://evil.test", AUD, None, None);
        assert_eq!(
            verify(
                &token,
                "https://token.actions.githubusercontent.com",
                AUD,
                now()
            ),
            Err(VerifyError::BadIssuer)
        );
    }

    #[test]
    fn time_bounds_hold_with_skew() {
        let iss = "https://token.actions.githubusercontent.com";
        let future_nbf = tk::mint(
            iss,
            AUD,
            None,
            Some(serde_json::json!({"nbf": now() + 600})),
        );
        assert_eq!(
            verify(&future_nbf, iss, AUD, now()),
            Err(VerifyError::NotYetValid)
        );
        let future_iat = tk::mint(
            iss,
            AUD,
            None,
            Some(serde_json::json!({"iat": now() + 600})),
        );
        assert_eq!(
            verify(&future_iat, iss, AUD, now()),
            Err(VerifyError::NotYetValid)
        );
        // Absent nbf/iat verify: GitHub always sends them, strictness is on
        // exp (required) plus honoring both when present.
        let no_bounds = tk::mint(
            iss,
            AUD,
            None,
            Some(serde_json::json!({"nbf": null, "iat": null})),
        );
        assert!(verify(&no_bounds, iss, AUD, now()).is_ok());
    }

    #[test]
    fn alg_confusion_refuses_before_crypto() {
        let iss = "https://token.actions.githubusercontent.com";
        let payload = serde_json::json!({
            "iss": iss, "aud": AUD, "exp": now() + 300, "repository": "o/r",
        });
        // `none`: empty signature, valid shape otherwise.
        let none = format!(
            "{}.",
            tk::parts(
                &serde_json::json!({"alg": "none", "kid": "test-1"}),
                &payload
            )
        );
        assert_eq!(verify(&none, iss, AUD, now()), Err(VerifyError::BadAlg));
        // HS256 with junk: refuses on `alg`, never reaches HMAC.
        let hs = tk::attach(
            &tk::parts(
                &serde_json::json!({"alg": "HS256", "kid": "test-1"}),
                &payload,
            ),
            b"junkjunkjunkjunkjunkjunkjunkjn",
        );
        assert_eq!(verify(&hs, iss, AUD, now()), Err(VerifyError::BadAlg));
        // Right alg, unknown kid: refuses without a key lookup.
        let kid = tk::mint(
            iss,
            AUD,
            Some(serde_json::json!({"alg": "RS256", "kid": "nope"})),
            None,
        );
        assert_eq!(verify(&kid, iss, AUD, now()), Err(VerifyError::UnknownKid));
    }

    #[test]
    fn tampered_payload_fails_signature() {
        let iss = "https://token.actions.githubusercontent.com";
        let token = tk::mint(iss, AUD, None, None);
        let mut segments: Vec<String> = token.split('.').map(str::to_string).collect();
        let mut raw = segments[1].clone().into_bytes();
        raw[10] ^= 1;
        segments[1] = String::from_utf8(raw).expect("b64 stays ascii");
        assert_eq!(
            verify(&segments.join("."), iss, AUD, now()),
            Err(VerifyError::BadSignature)
        );
    }

    #[test]
    fn shape_failures_are_malformed() {
        let iss = "https://token.actions.githubusercontent.com";
        assert_eq!(
            verify("not-a-jwt", iss, AUD, now()),
            Err(VerifyError::Malformed)
        );
        assert_eq!(verify("", iss, AUD, now()), Err(VerifyError::Malformed));
        // Oversized input refuses before parsing.
        assert_eq!(
            verify(&"a".repeat(MAX_TOKEN_BYTES + 1), iss, AUD, now()),
            Err(VerifyError::Malformed)
        );
        // Missing exp or repository: required claims.
        let no_exp = tk::mint(iss, AUD, None, Some(serde_json::json!({"exp": null})));
        assert_eq!(
            verify(&no_exp, iss, AUD, now()),
            Err(VerifyError::Malformed)
        );
        let no_repo = tk::mint(
            iss,
            AUD,
            None,
            Some(serde_json::json!({"repository": null})),
        );
        assert_eq!(
            verify(&no_repo, iss, AUD, now()),
            Err(VerifyError::Malformed)
        );
        // A repository that fails shape validation never matches a policy.
        let evil = tk::mint(
            iss,
            AUD,
            None,
            Some(serde_json::json!({"repository": "../evil"})),
        );
        assert_eq!(verify(&evil, iss, AUD, now()), Err(VerifyError::Malformed));
    }

    #[tokio::test]
    async fn run_exchange_valid_and_repo_mismatch() {
        let (pool, _guard) = pool().await;
        let issuer = tk::spawn_issuer(tk::jwks_value()).await;
        let mut conn = pool.acquire().await.expect("acquire");
        let principal = ensure_ci_principal(&mut conn, "o/r")
            .await
            .expect("principal");
        create_policy(
            &mut conn,
            &NewTrustPolicy {
                principal_id: principal,
                label: String::new(),
                repository: "o/r".to_string(),
                repository_id: Some(42),
                ref_pattern: Some("refs/heads/*".to_string()),
                environment_pattern: None,
                job_workflow_ref_pattern: None,
                scopes: vec![Scope::ProjectDeploy],
                resource: Resource::Project {
                    project_id: "app".to_string(),
                },
            },
        )
        .await
        .expect("policy");
        drop(conn);
        let token = tk::mint(&issuer, AUD, None, None);
        let (matched, claims) = run_exchange(&pool, &issuer, AUD, &token, now())
            .await
            .expect("valid exchange");
        assert_eq!(matched.repository, "o/r");
        assert_eq!(claims.sha.as_deref(), Some("abc123def456"));
        // A token for another repository resolves zero policies.
        let evil = tk::mint(
            &issuer,
            AUD,
            None,
            Some(serde_json::json!({"repository": "o/evil", "repository_id": 99})),
        );
        assert!(run_exchange(&pool, &issuer, AUD, &evil, now())
            .await
            .is_err());
        // A pinned repository id that changed (rename/re-creation) refuses.
        let renamed = tk::mint(
            &issuer,
            AUD,
            None,
            Some(serde_json::json!({"repository_id": 43})),
        );
        assert!(run_exchange(&pool, &issuer, AUD, &renamed, now())
            .await
            .is_err());
        // A ref outside the pattern refuses.
        let tag = tk::mint(
            &issuer,
            AUD,
            None,
            Some(serde_json::json!({"ref": "refs/tags/v1"})),
        );
        assert!(run_exchange(&pool, &issuer, AUD, &tag, now())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn unknown_kid_refetches_once_on_rotation() {
        let (pool, _guard) = pool().await;
        // JWKS with the fixture key under kid "old" only.
        let mut first = tk::jwks_value();
        first["keys"][0]["kid"] = serde_json::json!("old");
        let srv = tk::spawn_issuer_with(first).await;
        // Prime the cache with the old document.
        let primed = jwks_for_kid(&pool, &srv.url, "old", now())
            .await
            .expect("prime");
        assert!(primed.find("old").is_some());
        assert_eq!(jwks_hits(&srv), 1);
        // Rotate to the fixture kid and age the cache past the refetch
        // window: the unknown kid triggers exactly one refetch.
        *srv.jwks.write().await = tk::jwks_value();
        backdate_cache(&pool, &srv.url, 2).await;
        let rotated = jwks_for_kid(&pool, &srv.url, "test-1", now())
            .await
            .expect("rotation refetch");
        assert!(rotated.find("test-1").is_some());
        assert_eq!(jwks_hits(&srv), 2);
        // A truly unknown kid still fails after the refetch.
        backdate_cache(&pool, &srv.url, 2).await;
        assert_eq!(
            jwks_for_kid(&pool, &srv.url, "nope", now()).await,
            Err(JwksError::UnknownKid)
        );
    }

    #[tokio::test]
    async fn unknown_kid_rate_limits_refetch() {
        let (pool, _guard) = pool().await;
        let srv = tk::spawn_issuer_with(tk::jwks_value()).await;
        // Prime with a fresh fetch.
        let _ = jwks_for_kid(&pool, &srv.url, "test-1", now())
            .await
            .expect("prime");
        assert_eq!(jwks_hits(&srv), 1);
        // Fresh cache + unknown kid: no refetch, immediate refusal.
        assert_eq!(
            jwks_for_kid(&pool, &srv.url, "nope", now()).await,
            Err(JwksError::UnknownKid)
        );
        assert_eq!(jwks_hits(&srv), 1);
    }

    #[tokio::test]
    async fn issuer_outage_serves_stale_or_fails_closed() {
        let (pool, _guard) = pool().await;
        // No cache and no issuer: fail closed, no row written.
        let dead = "http://127.0.0.1:1";
        assert_eq!(
            jwks_for_kid(&pool, dead, "test-1", now()).await,
            Err(JwksError::Unavailable)
        );
        assert!(run_exchange(&pool, dead, AUD, "x.y.z", now())
            .await
            .is_err());
        // Primed cache aged past max age but within the stale grace window +
        // dead issuer: the cached key still resolves, so in-flight exchanges
        // keep working through a short outage.
        let mut srv = tk::spawn_issuer_with(tk::jwks_value()).await;
        let primed = jwks_for_kid(&pool, &srv.url, "test-1", now())
            .await
            .expect("prime");
        assert!(primed.find("test-1").is_some());
        backdate_cache(&pool, &srv.url, 25).await;
        srv.kill();
        // The aborted listener may take a moment to refuse; the stale cache
        // answers either way, so one call suffices.
        let stale = jwks_for_kid(&pool, &srv.url, "test-1", now())
            .await
            .expect("stale");
        assert!(stale.find("test-1").is_some());
    }

    #[tokio::test]
    async fn max_aged_hit_forces_refresh() {
        let (pool, _guard) = pool().await;
        let srv = tk::spawn_issuer_with(tk::jwks_value()).await;
        let _ = jwks_for_kid(&pool, &srv.url, "test-1", now())
            .await
            .expect("prime");
        assert_eq!(jwks_hits(&srv), 1);
        // Past max age the hit no longer answers: exactly one refetch.
        backdate_cache(&pool, &srv.url, 25).await;
        let doc = jwks_for_kid(&pool, &srv.url, "test-1", now())
            .await
            .expect("refetch");
        assert!(doc.find("test-1").is_some());
        assert_eq!(jwks_hits(&srv), 2);
    }

    #[tokio::test]
    async fn stale_past_grace_fails_closed() {
        let (pool, _guard) = pool().await;
        let mut srv = tk::spawn_issuer_with(tk::jwks_value()).await;
        let _ = jwks_for_kid(&pool, &srv.url, "test-1", now())
            .await
            .expect("prime");
        // Max age plus grace exhausted, then the issuer goes dark: no
        // live-or-graced document holds the key, so fail closed.
        backdate_cache(&pool, &srv.url, 49).await;
        srv.kill();
        assert_eq!(
            jwks_for_kid(&pool, &srv.url, "test-1", now()).await,
            Err(JwksError::Unavailable)
        );
    }

    #[tokio::test]
    async fn port_shifted_jwks_uri_refuses() {
        let (pool, _guard) = pool().await;
        // Discovery pointing the JWKS at the same host but a different
        // port: a different server, so no fetch, no keys. (The JWKS server
        // below never runs — nothing listens on the shifted port.)
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let shifted = port.wrapping_add(1).max(2);
        let app = axum::Router::new().route(
            "/.well-known/openid-configuration",
            axum::routing::get(move || async move {
                axum::Json(serde_json::json!({
                    "issuer": format!("http://127.0.0.1:{port}"),
                    "jwks_uri": format!("http://127.0.0.1:{shifted}/jwks"),
                }))
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let issuer = format!("http://127.0.0.1:{port}");
        assert!(fetch_jwks_for_issuer(&issuer).await.is_none());
        assert_eq!(
            jwks_for_kid(&pool, &issuer, "test-1", now()).await,
            Err(JwksError::Unavailable)
        );
    }

    #[test]
    fn policy_requires_ref_or_workflow() {
        let mut bare = NewTrustPolicy {
            principal_id: "ci".to_string(),
            label: String::new(),
            repository: "o/r".to_string(),
            repository_id: None,
            ref_pattern: None,
            environment_pattern: Some("production".to_string()),
            job_workflow_ref_pattern: None,
            scopes: vec![Scope::ProjectDeploy],
            resource: Resource::Project {
                project_id: "app".to_string(),
            },
        };
        // Environment alone does not count: the claim is often absent, and a
        // bare repository binding would hand deploy rights to any fork PR
        // via `pull_request_target`.
        assert!(validate_new_policy(&bare).is_err());
        bare.environment_pattern = None;
        assert!(validate_new_policy(&bare).is_err());
        bare.ref_pattern = Some("refs/heads/*".to_string());
        assert!(validate_new_policy(&bare).is_ok());
        bare.ref_pattern = None;
        bare.job_workflow_ref_pattern =
            Some("o/r/.github/workflows/ci.yml@refs/heads/main".to_string());
        assert!(validate_new_policy(&bare).is_ok());
    }

    #[tokio::test]
    async fn foreign_jwks_uri_refuses() {
        let (pool, _guard) = pool().await;
        // Discovery pointing the JWKS at a foreign host: no fetch, no keys.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let app = axum::Router::new().route(
            "/.well-known/openid-configuration",
            axum::routing::get(move || async move {
                axum::Json(serde_json::json!({
                    "issuer": format!("http://127.0.0.1:{port}"),
                    "jwks_uri": "https://example.test/jwks",
                }))
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let issuer = format!("http://127.0.0.1:{port}");
        assert!(fetch_jwks_for_issuer(&issuer).await.is_none());
        assert_eq!(
            jwks_for_kid(&pool, &issuer, "test-1", now()).await,
            Err(JwksError::Unavailable)
        );
    }

    fn jwks_hits(srv: &tk::TestIssuer) -> usize {
        srv.jwks_hits.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn backdate_cache(pool: &SqlitePool, issuer: &str, hours: i64) {
        let stale = (chrono::Utc::now() - chrono::Duration::hours(hours))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE oidc_jwks_cache SET fetched_at = ? WHERE issuer = ?")
            .bind(&stale)
            .bind(issuer)
            .execute(pool)
            .await
            .expect("backdate");
    }
}
