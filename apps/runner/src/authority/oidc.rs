//! OIDC trust for token exchange (stack spec §4.4 Machines): GitHub Actions
//! and Cello workload identity share `POST /oauth/token` (RFC 8693
//! token-exchange grant). Nothing long-lived is stored with the issuer; the
//! runner verifies the subject token itself and mints a grant of at most
//! 1 hour.
//!
//! GitHub trust rules, enforced in this order:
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
//! Workload trust rules (Cello worker JWTs), enforced in this order:
//!
//! 1. The unverified `iss` must equal an issuer a live project's
//!    production deploy recorded (account or federated issuer); anything
//!    else — including the GitHub issuer, which takes the GitHub path —
//!    refuses without further work.
//! 2. The token must be a compact JWT signed `RS256` or `ES256` (Cello's
//!    default is ES256; `p256` verifies it — ring's P-256 path is broken
//!    on this machine, see `Cargo.toml`). `alg` reads exactly one of those
//!    strings before any crypto runs.
//! 3. `kid` must name a key in the fleet's JWKS, fetched from the fleet's
//!    loopback listener — never the public internet — via the project's
//!    recorded `listen_port`, and cached under the same staleness bounds
//!    as the GitHub path. The loopback discovery's `issuer` must equal
//!    the recorded issuer the lookup started from.
//! 4. Claims are strict: `iss` exactly the recorded issuer, `aud` contains
//!    the runner API origin, `exp`/`nbf`/`iat` hold with
//!    [`CLOCK_SKEW_SECS`] of skew, `sub` exactly one of the project's
//!    recorded subjects, `jti` present and never seen before (single-use:
//!    the mint transaction inserts it, so a replay loses the race).
//! 5. An operator-configured per-project workload policy must exist —
//!    default none, so no policy refuses — and the minted grant carries
//!    exactly its scopes on the project (never the instance, never a
//!    target) for at most `min(token remaining, 1 hour)`.
//!
//! Every failure below — bad token, unknown repo or issuer, pattern or
//! subject miss, missing policy, replayed `jti` — reads as one generic
//! `invalid_grant` upstream. The specific [`VerifyError`] stays
//! server-side (fixed-word audit outcomes), so responses never oracle which
//! check failed.

use sqlx::{SqliteConnection, SqlitePool};
use std::future::Future;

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
// Token verification (RS256 + ES256)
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

/// One verification key from a JWKS document: RSA (GitHub) or P-256
/// (Cello's ES256 default — verified with `p256`, never ring, whose P-256
/// path is broken on this machine).
#[derive(Debug, Clone, PartialEq)]
pub struct JwkKey {
    pub kid: String,
    pub material: JwkKeyMaterial,
}

/// A verification key's bytes: RSA modulus/exponent, or a P-256 point.
#[derive(Debug, Clone, PartialEq)]
pub enum JwkKeyMaterial {
    Rsa { n: Vec<u8>, e: Vec<u8> },
    EcP256 { x: Vec<u8>, y: Vec<u8> },
}

/// A parsed JWKS document: the RSA and P-256 keys only, everything else ignored.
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

/// Parse a JWKS document: keep RSA keys with usable `kid`/`n`/`e` and
/// P-256 keys with usable `kid`/`x`/`y`, skip the rest. Moduli outside
/// 2048–4096 bits refuse (GitHub serves 2048; a tiny modulus is a forgery
/// or a broken fixture); P-256 coordinates must decode to exactly 32
/// bytes each.
pub fn parse_jwks(value: &serde_json::Value) -> Option<JwksDoc> {
    let keys = value.get("keys")?.as_array()?;
    let mut doc = JwksDoc::default();
    for key in keys {
        let kid = key.get("kid")?.as_str()?;
        if kid.is_empty() || kid.len() > 256 {
            continue;
        }
        let material = match key.get("kty")?.as_str()? {
            "RSA" => {
                let n = b64url_decode(key.get("n")?.as_str()?)?;
                let e = b64url_decode(key.get("e")?.as_str()?)?;
                if n.len() < 256 || n.len() > 512 || e.is_empty() || e.len() > 8 {
                    continue;
                }
                JwkKeyMaterial::Rsa { n, e }
            }
            "EC" => {
                if key.get("crv")?.as_str()? != "P-256" {
                    continue;
                }
                let x = b64url_decode(key.get("x")?.as_str()?)?;
                let y = b64url_decode(key.get("y")?.as_str()?)?;
                if x.len() != 32 || y.len() != 32 {
                    continue;
                }
                JwkKeyMaterial::EcP256 { x, y }
            }
            _ => continue,
        };
        doc.keys.push(JwkKey {
            kid: kid.to_string(),
            material,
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

/// Verify a raw R‖S ES256 signature over `message` with a P-256 point.
/// Pure-`p256`: ring's P-256 verify path rejects its own signatures on
/// this machine (see `Cargo.toml`), so ring never touches this key type.
fn ec_p256_verify(x: &[u8], y: &[u8], message: &[u8], signature: &[u8]) -> bool {
    use p256::ecdsa::{signature::Verifier, Signature, VerifyingKey};
    if signature.len() != 64 || x.len() != 32 || y.len() != 32 {
        return false;
    }
    let mut point = [0u8; 65];
    point[0] = 0x04;
    point[1..33].copy_from_slice(x);
    point[33..65].copy_from_slice(y);
    let Ok(key) = VerifyingKey::from_sec1_bytes(&point) else {
        return false;
    };
    let Ok(sig) = Signature::from_bytes(signature.into()) else {
        return false;
    };
    key.verify(message, &sig).is_ok()
}

fn claim_i64(value: Option<&serde_json::Value>) -> Option<i64> {
    match value {
        Some(serde_json::Value::Number(n)) => n.as_i64(),
        Some(serde_json::Value::String(s)) => s.parse::<i64>().ok(),
        _ => None,
    }
}

/// Split a compact JWT without verifying anything: the header, the signing
/// input, the raw signature, and the raw payload segment. Every verifier
/// below shares this shape check, so a malformed token refuses identically
/// on both trust paths. The payload parses only after the signature
/// verifies — a tampered payload reads as a bad signature, never as a
/// parse error.
fn split_token(token: &str) -> Result<(serde_json::Value, String, Vec<u8>, &str), VerifyError> {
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
    let signature = b64url_decode(sig_b64).ok_or(VerifyError::Malformed)?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    Ok((header, signing_input, signature, payload_b64))
}

/// Parse the payload segment after the signature verified.
fn parse_payload(payload_b64: &str) -> Result<serde_json::Value, VerifyError> {
    let payload_bytes = b64url_decode(payload_b64).ok_or(VerifyError::Malformed)?;
    serde_json::from_slice(&payload_bytes).map_err(|_| VerifyError::Malformed)
}

/// The `kid` in a token header, without verifying anything. Empty,
/// overlong, or missing names refuse before the JWKS is consulted.
fn header_kid(header: &serde_json::Value) -> Result<&str, VerifyError> {
    header
        .get("kid")
        .and_then(|k| k.as_str())
        .filter(|k| !k.is_empty() && k.len() <= 256)
        .ok_or(VerifyError::UnknownKid)
}

/// Strict issuer/audience/expiry shared by both trust paths: `iss` equals
/// the expected issuer, `aud` contains the expected audience (string or
/// array form), `exp` required, `nbf`/`iat` honored when present, all with
/// [`CLOCK_SKEW_SECS`] of skew.
fn check_issuer_audience_expiry(
    payload: &serde_json::Value,
    expected_aud: &str,
    expected_iss: &str,
    now_unix: i64,
) -> Result<(), VerifyError> {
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
    Ok(())
}

/// Verify the signature a token header names: exact `RS256` over an RSA
/// key, exact `ES256` over a P-256 key. Anything else — `none`, HS256
/// confusion, or an `alg`/key-type mismatch — refuses before any crypto
/// runs.
fn verify_header_signature(
    header: &serde_json::Value,
    key: &JwkKey,
    signing_input: &str,
    signature: &[u8],
) -> Result<(), VerifyError> {
    match header.get("alg").and_then(|a| a.as_str()) {
        Some("RS256") => match &key.material {
            JwkKeyMaterial::Rsa { n, e } => {
                if rsa_verify(n, e, signing_input.as_bytes(), signature) {
                    Ok(())
                } else {
                    Err(VerifyError::BadSignature)
                }
            }
            _ => Err(VerifyError::BadAlg),
        },
        Some("ES256") => match &key.material {
            JwkKeyMaterial::EcP256 { x, y } => {
                if ec_p256_verify(x, y, signing_input.as_bytes(), signature) {
                    Ok(())
                } else {
                    Err(VerifyError::BadSignature)
                }
            }
            _ => Err(VerifyError::BadAlg),
        },
        _ => Err(VerifyError::BadAlg),
    }
}

/// Verify a subject token against a JWKS document: exact `RS256`, known
/// `kid`, signature over the raw signing input, then strict claims —
/// `iss` equals the issuer, `aud` contains the expected audience
/// (string or array form), `exp` required, `nbf`/`iat` honored when
/// present, all with [`CLOCK_SKEW_SECS`] of skew. ES256 verifies too when
/// the named key is P-256; the GitHub path only ever names RSA keys, so
/// its behavior is unchanged.
pub fn verify_token(
    token: &str,
    expected_aud: &str,
    expected_iss: &str,
    jwks: &JwksDoc,
    now_unix: i64,
) -> Result<GhClaims, VerifyError> {
    let (header, signing_input, signature, payload_b64) = split_token(token)?;
    if header.get("alg").and_then(|a| a.as_str()) != Some("RS256") {
        return Err(VerifyError::BadAlg);
    }
    let kid = header_kid(&header)?.to_string();
    let key = jwks.find(&kid).ok_or(VerifyError::UnknownKid)?;
    verify_header_signature(&header, key, &signing_input, &signature)?;
    let payload = parse_payload(payload_b64)?;
    check_issuer_audience_expiry(&payload, expected_aud, expected_iss, now_unix)?;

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
///
/// `fetch` is the issuer's JWKS fetch, passed as an un-awaited future so
/// the cache decides whether it runs at all: the GitHub path passes
/// [`fetch_jwks_for_issuer`], the workload path passes
/// [`fetch_workload_jwks`]. Same staleness bounds either way.
pub async fn jwks_for_kid_with(
    pool: &SqlitePool,
    issuer: &str,
    kid: &str,
    now_unix: i64,
    fetch: impl Future<Output = Option<JwksDoc>>,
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
    match fetch.await {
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

/// The GitHub path's fetch plugged into the shared staleness flow.
pub async fn jwks_for_kid(
    pool: &SqlitePool,
    issuer: &str,
    kid: &str,
    now_unix: i64,
) -> Result<JwksDoc, JwksError> {
    jwks_for_kid_with(pool, issuer, kid, now_unix, fetch_jwks_for_issuer(issuer)).await
}

/// Re-encode a parsed JWKS for the cache row (keys only — the form
/// [`parse_jwks`] consumes, so a stored row always re-parses). RSA and
/// P-256 keys round-trip with their own fields.
fn jwks_to_json(doc: &JwksDoc) -> serde_json::Value {
    use base64::Engine as _;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let keys: Vec<serde_json::Value> = doc
        .keys
        .iter()
        .map(|k| match &k.material {
            JwkKeyMaterial::Rsa { n, e } => serde_json::json!({
                "kty": "RSA",
                "kid": k.kid,
                "n": encode(n),
                "e": encode(e),
            }),
            JwkKeyMaterial::EcP256 { x, y } => serde_json::json!({
                "kty": "EC",
                "crv": "P-256",
                "kid": k.kid,
                "x": encode(x),
                "y": encode(y),
            }),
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

// ---------------------------------------------------------------------------
// Cello workload trust
// ---------------------------------------------------------------------------

/// A verified Cello workload token: the worker subject it is bound to,
/// the single-use token id, and the expiry the grant TTL derives from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadClaims {
    pub sub: String,
    pub jti: String,
    pub exp: i64,
}

/// The `iss` a token carries, without verifying anything. `None` means the
/// token is not even shaped like a JWT — no recorded-issuer lookup ever
/// runs on it. The caller routes GitHub's issuer to the GitHub path; every
/// other `iss` takes the workload lookup (unknown issuers refuse there).
pub fn peek_issuer(token: &str) -> Option<String> {
    let mut parts = token.split('.');
    let payload_b64 = parts.nth(1)?;
    if parts.next().is_none() || parts.next().is_some() {
        return None;
    }
    let payload_bytes = b64url_decode(payload_b64)?;
    let payload: serde_json::Value = serde_json::from_slice(&payload_bytes).ok()?;
    let iss = payload.get("iss")?.as_str()?;
    if iss.is_empty() || iss.len() > 512 {
        return None;
    }
    Some(iss.to_string())
}

/// A tight value for workload claims: non-empty, bounded, no whitespace or
/// control characters — safe to compare, store, and audit.
fn clean_workload_value(value: &str) -> Option<String> {
    if value.is_empty()
        || value.len() > 256
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(value.to_string())
}

/// Verify a Cello workload token against a JWKS document: exact `RS256`
/// or exact `ES256`, known `kid`, signature over the raw signing input,
/// then the shared issuer/audience/expiry core, then the workload claims
/// (`sub` like `worker:<id>`, a present `jti`). Policy matching, subject
/// binding, and replay detection are the caller's ([`run_workload_exchange`]).
pub fn verify_workload_token(
    token: &str,
    expected_aud: &str,
    expected_iss: &str,
    jwks: &JwksDoc,
    now_unix: i64,
) -> Result<WorkloadClaims, VerifyError> {
    let (header, signing_input, signature, payload_b64) = split_token(token)?;
    let kid = header_kid(&header)?.to_string();
    let key = jwks.find(&kid).ok_or(VerifyError::UnknownKid)?;
    verify_header_signature(&header, key, &signing_input, &signature)?;
    let payload = parse_payload(payload_b64)?;
    check_issuer_audience_expiry(&payload, expected_aud, expected_iss, now_unix)?;
    let sub = payload
        .get("sub")
        .and_then(|s| s.as_str())
        .and_then(clean_workload_value)
        .ok_or(VerifyError::Malformed)?;
    if !sub.starts_with("worker:") {
        return Err(VerifyError::Malformed);
    }
    let jti = payload
        .get("jti")
        .and_then(|s| s.as_str())
        .and_then(clean_workload_value)
        .ok_or(VerifyError::Malformed)?;
    let exp = claim_i64(payload.get("exp")).ok_or(VerifyError::Malformed)?;
    Ok(WorkloadClaims { sub, jti, exp })
}

// ---------------------------------------------------------------------------
// Workload policies (one per project, operator-configured)
// ---------------------------------------------------------------------------

/// What `workload-trust add` stores: the project the grant is scoped to
/// plus its scopes. No patterns, no repository binding — the recorded
/// deployment identity is the binding. The default is no row, which
/// refuses: a project exchanges nothing until an operator registers it.
#[derive(Debug, Clone)]
pub struct NewWorkloadPolicy {
    pub project_id: String,
    pub scopes: Vec<Scope>,
}

/// A stored workload policy row.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkloadPolicy {
    pub id: String,
    pub principal_id: String,
    pub project_id: String,
    pub scopes: Vec<Scope>,
    pub created_at: String,
}

type WorkloadPolicyRow = (String, String, String, String, String);

/// Shape-check a new policy, shared by the API layer: a present project
/// id, at least one scope, never `instance:admin` (workload grants mint
/// on a workload principal, which can never hold it — the same rule as
/// `grant create`).
pub fn validate_new_workload_policy(policy: &NewWorkloadPolicy) -> Result<(), &'static str> {
    if policy.project_id.is_empty() || policy.project_id.len() > 128 {
        return Err("project_id must be 1-128 characters");
    }
    if policy.scopes.is_empty() {
        return Err("at least one scope is required");
    }
    if policy
        .scopes
        .iter()
        .any(|s| matches!(s, Scope::InstanceAdmin))
    {
        return Err("workload policies never carry instance:admin");
    }
    Ok(())
}

fn workload_policy_from_row(row: WorkloadPolicyRow) -> Option<WorkloadPolicy> {
    let (id, principal_id, project_id, scopes_json, created_at) = row;
    Some(WorkloadPolicy {
        id,
        principal_id,
        project_id,
        scopes: super::parse_scopes(&scopes_json),
        created_at,
    })
}

/// Find the `workload` principal for this project, or mint it. One per
/// project; never auto-deleted (its grants outlive policy edits, and the
/// operator disables it explicitly).
pub async fn ensure_workload_principal(
    conn: &mut SqliteConnection,
    project_id: &str,
) -> Result<String, sqlx::Error> {
    let display = format!("workload:{project_id}");
    if let Some(id) = sqlx::query_scalar::<_, String>(
        "SELECT id FROM principal WHERE kind = 'workload' AND display = ? AND disabled_at IS NULL",
    )
    .bind(&display)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(id);
    }
    let id = new_id();
    super::create_principal(&mut *conn, &id, "workload", &display).await?;
    Ok(id)
}

/// Insert or replace the project's policy (one row per project): the
/// second `POST` updates the scopes instead of stacking rows. Returns the
/// stored row.
pub async fn upsert_workload_policy(
    conn: &mut SqliteConnection,
    policy: &NewWorkloadPolicy,
    principal_id: &str,
) -> Result<WorkloadPolicy, sqlx::Error> {
    let now = now_iso();
    let scopes = scopes_json(&policy.scopes);
    sqlx::query(
        "INSERT INTO workload_policies (id, principal_id, project_id, scopes, created_at) VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT (project_id) DO UPDATE SET principal_id = excluded.principal_id, scopes = excluded.scopes",
    )
    .bind(new_id())
    .bind(principal_id)
    .bind(&policy.project_id)
    .bind(&scopes)
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    workload_policy_for_project_conn(&mut *conn, &policy.project_id)
        .await?
        .ok_or_else(|| sqlx::Error::RowNotFound)
}

async fn workload_policy_for_project_conn(
    conn: &mut SqliteConnection,
    project_id: &str,
) -> Result<Option<WorkloadPolicy>, sqlx::Error> {
    let row: Option<WorkloadPolicyRow> = sqlx::query_as(
        "SELECT id, principal_id, project_id, scopes, created_at FROM workload_policies WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.and_then(workload_policy_from_row))
}

/// The project's policy, if an operator registered one. `None` is the
/// default — and the default refuses.
pub async fn workload_policy_for_project(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<Option<WorkloadPolicy>, sqlx::Error> {
    let row: Option<WorkloadPolicyRow> = sqlx::query_as(
        "SELECT id, principal_id, project_id, scopes, created_at FROM workload_policies WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(workload_policy_from_row))
}

pub async fn list_workload_policies(pool: &SqlitePool) -> Result<Vec<WorkloadPolicy>, sqlx::Error> {
    let rows: Vec<WorkloadPolicyRow> = sqlx::query_as(
        "SELECT id, principal_id, project_id, scopes, created_at FROM workload_policies ORDER BY created_at DESC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(workload_policy_from_row)
        .collect())
}

/// Delete the project's policy: in-flight exchanges holding the row
/// already matched still mint (they verified against it); new exchanges
/// resolve no policy and read as `invalid_grant`.
pub async fn delete_workload_policy(
    conn: &mut SqliteConnection,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("DELETE FROM workload_policies WHERE id = ?")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(done.rows_affected() == 1)
}

// ---------------------------------------------------------------------------
// Recorded identity lookup + loopback JWKS
// ---------------------------------------------------------------------------

/// The identity in force for a live project: the app plus every subject
/// its recent production OIDC deploys recorded (rename grace — the newest
/// rows first, so a redeploy after a rename keeps the old worker's last
/// minute of tokens working until they expire).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIdentity {
    pub app_id: String,
    pub subjects: Vec<String>,
}

type RecordedIdentityRow = (String, Option<String>, Option<String>, Option<String>);

/// The recorded identity for `issuer` (account or federated), when a live
/// project's production deploy recorded it: the app plus up to eight
/// recent subjects. Preview-environment rows never match (`environment_id
/// IS NULL`): preview code is often PR-controlled, so preview workers get
/// no project grant — they fail closed here.
pub async fn live_project_identity(
    pool: &SqlitePool,
    issuer: &str,
) -> Result<Option<ProjectIdentity>, sqlx::Error> {
    let rows: Vec<RecordedIdentityRow> = sqlx::query_as(
        "SELECT d.app_id, d.workload_issuer, d.workload_federated_issuer, d.workload_subject \
         FROM deploy d JOIN app a ON a.id = d.app_id \
         WHERE d.status = 'success' AND d.environment_id IS NULL \
           AND d.workload_subject IS NOT NULL \
           AND (d.workload_issuer = ? OR d.workload_federated_issuer = ?) \
         ORDER BY d.created_at DESC LIMIT 8",
    )
    .bind(issuer)
    .bind(issuer)
    .fetch_all(pool)
    .await?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let app_id = first.0.clone();
    let mut subjects = Vec::new();
    for row in &rows {
        if row.0 != app_id {
            continue;
        }
        if let Some(subject) = row.3.clone() {
            if !subject.is_empty() && !subjects.contains(&subject) {
                subjects.push(subject);
            }
        }
    }
    if subjects.is_empty() {
        return Ok(None);
    }
    Ok(Some(ProjectIdentity { app_id, subjects }))
}

/// The fleet's loopback base for a project: its own `listen_port` on
/// loopback, the same listener the runner POSTs `/reload` next to (the
/// public listener, bound to loopback, serves `/_cello/oidc/*` without an
/// operator token). `None` when the app or its port is gone — the exchange
/// fails closed.
pub async fn fleet_loopback_for_project(
    pool: &SqlitePool,
    app_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let app = crate::db::get_app(pool, app_id).await?;
    Ok(app
        .and_then(|app| app.listen_port)
        .map(|port| format!("http://127.0.0.1:{port}")))
}

/// A loopback base is exactly `http://127.0.0.1:<port>`: nothing else is
/// ever fetched, so a hostile recorded value cannot steer the JWKS fetch
/// off the fleet.
fn valid_loopback_base(base: &str) -> bool {
    let Some(port) = base.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit())
}

/// The account segment of a recorded issuer:
/// `<origin>/_cello/oidc/accounts/<account>` (or the federated issuer with
/// a trailing `/federated`, which names the same account). The account must
/// pass the same charset Cello enforces, so a hostile recorded value cannot
/// smuggle path traversal into the loopback fetch URL.
fn account_from_issuer(issuer: &str) -> Option<&str> {
    let account = issuer.rsplit_once("/_cello/oidc/accounts/")?.1;
    let account = account.strip_suffix("/federated").unwrap_or(account);
    if account.is_empty()
        || account.len() > 64
        || !account
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(account)
}

/// Fetch the JWKS for a recorded workload issuer from the fleet's
/// loopback listener — never the public internet. The loopback discovery
/// document must report exactly the recorded issuer (binding the answer to
/// the lookup that chose the fleet); the keys come from the loopback
/// `jwks.json` next to it, never from the discovery's public `jwks_uri`.
/// Anything unexpected — unreachable fleet, mismatched issuer, unparsable
/// keys — is `None`, and the exchange fails closed.
pub async fn fetch_workload_jwks(recorded_issuer: &str, loopback_base: &str) -> Option<JwksDoc> {
    if !valid_loopback_base(loopback_base) {
        return None;
    }
    let account = account_from_issuer(recorded_issuer)?;
    let client = http_client()?;
    // The recorded issuer decides which document to read: Cello serves a
    // separate discovery document for the federated issuer reporting the
    // federated issuer, while the keys live under the account path either
    // way.
    let discovery_path = if recorded_issuer.ends_with("/federated") {
        format!("/_cello/oidc/accounts/{account}/federated/.well-known/openid-configuration")
    } else {
        format!("/_cello/oidc/accounts/{account}/.well-known/openid-configuration")
    };
    let discovery_url = format!("{loopback_base}{discovery_path}");
    let discovery = get_json(&client, &discovery_url).await?;
    if discovery.get("issuer")?.as_str()? != recorded_issuer {
        return None;
    }
    let jwks_url = format!("{loopback_base}/_cello/oidc/accounts/{account}/.well-known/jwks.json");
    parse_jwks(&get_json(&client, &jwks_url).await?)
}

/// The fleet's JWKS through the shared staleness flow (same max-age,
/// stale-grace, and refetch bounds as the GitHub path), keyed by the
/// recorded issuer in the same cache table.
pub async fn workload_jwks_for_kid(
    pool: &SqlitePool,
    issuer: &str,
    loopback_base: &str,
    kid: &str,
    now_unix: i64,
) -> Result<JwksDoc, JwksError> {
    jwks_for_kid_with(
        pool,
        issuer,
        kid,
        now_unix,
        fetch_workload_jwks(issuer, loopback_base),
    )
    .await
}

// ---------------------------------------------------------------------------
// Workload exchange + replay cache
// ---------------------------------------------------------------------------

/// How many distinct `jti` rows the replay table holds at most: the purge
/// on every exchange deletes expired rows first, then anything past this
/// cap (oldest expiry first), so a flood of distinct tokens cannot grow
/// the table without bound.
pub const WORKLOAD_JTI_CAP: i64 = 10_000;

/// The full workload verify-then-match pipeline: resolve the recorded
/// issuer to a live project, fetch the fleet JWKS over loopback, verify
/// the token, bind `sub` to a recorded subject, require a registered
/// policy, and cap the grant at `min(token remaining, 1 hour)`. `Err(())`
/// covers every failure — unknown issuer, bad signature, expired or
/// mis-audienced token, subject miss, missing policy, replayed `jti` — so
/// responses never oracle which check failed. The caller inserts the `jti`
/// and mints (plus audits) in its own transaction.
pub async fn run_workload_exchange(
    pool: &SqlitePool,
    token: &str,
    audience: &str,
    now_unix: i64,
) -> Result<(WorkloadPolicy, WorkloadClaims, String, i64), ()> {
    if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
        return Err(());
    }
    let issuer = peek_issuer(token).ok_or(())?;
    // GitHub tokens take the GitHub path even if a row ever recorded that
    // issuer: the two trust roots never share a lookup.
    if issuer == GITHUB_ISSUER {
        return Err(());
    }
    let identity = live_project_identity(pool, &issuer)
        .await
        .map_err(|_| ())?
        .ok_or(())?;
    let loopback = fleet_loopback_for_project(pool, &identity.app_id)
        .await
        .map_err(|_| ())?
        .ok_or(())?;
    let kid = peek_kid(token).ok_or(())?;
    let jwks = workload_jwks_for_kid(pool, &issuer, &loopback, &kid, now_unix)
        .await
        .map_err(|_| ())?;
    let claims =
        verify_workload_token(token, audience, &issuer, &jwks, now_unix).map_err(|_| ())?;
    if !identity.subjects.iter().any(|s| s == &claims.sub) {
        return Err(());
    }
    let policy = workload_policy_for_project(pool, &identity.app_id)
        .await
        .map_err(|_| ())?
        .ok_or(())?;
    let ttl = (claims.exp - now_unix).min(EXCHANGE_TTL_SECS);
    if ttl < 1 {
        return Err(());
    }
    // Opportunistic bound on the replay table; never fails the exchange.
    purge_workload_jtis(pool, now_unix).await;
    Ok((policy, claims, identity.app_id, ttl))
}

/// Mint the workload grant: exactly the policy's scopes on the project,
/// expiring `ttl_secs` after mint. Takes any executor so the handler
/// commits the grant, the `jti`, and the audit row in one transaction.
pub async fn mint_workload_grant<'e, E>(
    executor: E,
    policy: &WorkloadPolicy,
    ttl_secs: i64,
) -> Result<(super::grants::GrantMeta, String), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(ttl_secs))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let label = format!("workload {}", policy.project_id);
    let label = label.chars().take(128).collect::<String>();
    super::grants::create_grant_with_origin(
        executor,
        &super::NewGrant {
            principal_id: policy.principal_id.clone(),
            label,
            scopes: policy.scopes.clone(),
            resource: policy.resource(),
            expires_at: Some(expires_at),
        },
        "oidc",
    )
    .await
}

impl WorkloadPolicy {
    /// The grant resource: always the project. A workload grant is never
    /// instance-level (and never a target): the recorded identity that
    /// authorized it belongs to exactly one project.
    pub fn resource(&self) -> Resource {
        Resource::Project {
            project_id: self.project_id.clone(),
        }
    }
}

/// Insert a consumed `jti`: the primary key makes a replay lose the race
/// against the first mint inside the same transaction. Survives until the
/// token's expiry, when the purge removes it.
pub async fn insert_workload_jti<'e, E>(
    executor: E,
    jti: &str,
    expires_at_unix: i64,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query("INSERT INTO workload_jti (jti, expires_at) VALUES (?, ?)")
        .bind(jti)
        .bind(expires_at_unix)
        .execute(executor)
        .await?;
    Ok(())
}

/// Drop expired `jti` rows, then anything past [`WORKLOAD_JTI_CAP`] (oldest
/// expiry first). Best-effort: the exchange runs it opportunistically, and
/// a failure never fails the exchange.
pub async fn purge_workload_jtis(pool: &SqlitePool, now_unix: i64) {
    let _ = sqlx::query("DELETE FROM workload_jti WHERE expires_at < ?")
        .bind(now_unix)
        .execute(pool)
        .await;
    let _ = sqlx::query(
        "DELETE FROM workload_jti WHERE jti NOT IN \
         (SELECT jti FROM workload_jti ORDER BY expires_at DESC LIMIT ?)",
    )
    .bind(WORKLOAD_JTI_CAP)
    .execute(pool)
    .await;
}

/// The audit outcome for a minted workload grant: a fixed word plus the
/// cleaned subject and token id, with the same tight charset as the GitHub
/// path so a hostile (but fleet-signed — i.e. worker-issued) value cannot
/// smuggle log breaks or JSON in.
pub fn audit_workload_outcome_for(claims: &WorkloadClaims) -> String {
    fn clean(value: &str) -> String {
        value
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.' | ':' | '@'))
            .take(128)
            .collect()
    }
    format!("ok sub={} jti={}", clean(&claims.sub), clean(&claims.jti))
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

#[cfg(test)]
mod workload_tests {
    use super::testkeys as tk;
    use super::*;
    use crate::db::connect;

    const AUD: &str = "https://api.example.test";

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority-workload");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    /// An ephemeral P-256 key plus its JWKS: Cello's ES256 default has no
    /// committed fixture (unlike the RSA one), and persistence buys
    /// nothing — the stub serves whatever key signs.
    struct EcKey {
        signing: p256::ecdsa::SigningKey,
        kid: &'static str,
        jwks: serde_json::Value,
    }

    fn ec_key(kid: &'static str) -> EcKey {
        use base64::Engine as _;
        let signing = loop {
            let secret: [u8; 32] = rand::random();
            if let Ok(sk) = p256::SecretKey::from_slice(&secret) {
                break p256::ecdsa::SigningKey::from(sk);
            }
        };
        let point = signing.verifying_key().to_sec1_bytes();
        let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let jwks = serde_json::json!({
            "keys": [{
                "kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig",
                "kid": kid,
                "x": encode(&point[1..33]),
                "y": encode(&point[33..65]),
            }],
        });
        EcKey { signing, kid, jwks }
    }

    fn b64url(bytes: &[u8]) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    /// An ES256 Cello-shaped token: `sub` like `worker:<id>`, a random
    /// `jti`, standard expiry bounds. `payload` overlays claims (`null`
    /// deletes one).
    fn ec_mint(key: &EcKey, issuer: &str, payload: Option<serde_json::Value>) -> String {
        use p256::ecdsa::signature::Signer as _;
        let mut claims = serde_json::json!({
            "iss": issuer,
            "aud": AUD,
            "exp": now() + 300,
            "nbf": now() - 10,
            "iat": now(),
            "sub": "worker:0123456789abcdef0123456789abcdef",
            "jti": format!("jti-{}", crate::models::new_id()),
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
        let header = serde_json::json!({"alg": "ES256", "typ": "JWT", "kid": key.kid});
        let input = format!(
            "{}.{}",
            b64url(header.to_string().as_bytes()),
            b64url(claims.to_string().as_bytes())
        );
        let sig: p256::ecdsa::Signature = key.signing.sign(input.as_bytes());
        format!("{input}.{}", b64url(&sig.to_bytes()))
    }

    /// An RS256 Cello-shaped token over the committed fixture key: same
    /// claims as [`ec_mint`], the fixture header (`kid: test-1`).
    fn rs_mint(issuer: &str, payload: Option<serde_json::Value>) -> String {
        let overlay = payload.unwrap_or_else(|| serde_json::json!({}));
        let mut full = serde_json::json!({
            "sub": "worker:0123456789abcdef0123456789abcdef",
            "jti": format!("jti-{}", crate::models::new_id()),
            "repository": null,
            "repository_id": null,
            "ref": null,
            "environment": null,
            "job_workflow_ref": null,
            "sha": null,
        });
        for (k, v) in overlay.as_object().expect("overlay").iter() {
            if v.is_null() {
                full.as_object_mut().expect("claims").remove(k);
            } else {
                full[k] = v.clone();
            }
        }
        tk::mint(issuer, AUD, None, Some(full))
    }

    /// A fleet-shaped loopback stub: account + federated discovery
    /// documents and JWKS under `/_cello/oidc/accounts/<acct>/`. The
    /// discovery `issuer` is exactly the recorded issuer under test, and
    /// the `jwks_uri` deliberately points at an unreachable public origin —
    /// the fetch must use the loopback path, never it.
    struct FleetStub {
        port: u16,
        issuer: String,
        federated_issuer: String,
        #[allow(dead_code)]
        handle: tokio::task::JoinHandle<()>,
    }

    async fn spawn_fleet(account: &str, jwks: serde_json::Value) -> FleetStub {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let issuer = format!("http://127.0.0.1:{port}/_cello/oidc/accounts/{account}");
        let federated_issuer = format!("{issuer}/federated");
        let serve_issuer = issuer.clone();
        let serve_federated = federated_issuer.clone();
        let account_path = format!("/_cello/oidc/accounts/{account}");
        let app = axum::Router::new()
            .route(
                &format!("{account_path}/.well-known/openid-configuration"),
                axum::routing::get(move || {
                    let issuer = serve_issuer.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "issuer": issuer,
                            "jwks_uri": "https://public.example.test/jwks.json",
                        }))
                    }
                }),
            )
            .route(
                &format!("{account_path}/federated/.well-known/openid-configuration"),
                axum::routing::get(move || {
                    let issuer = serve_federated.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "issuer": issuer,
                            "jwks_uri": "https://public.example.test/jwks.json",
                        }))
                    }
                }),
            )
            .route(
                &format!("{account_path}/.well-known/jwks.json"),
                axum::routing::get(move || {
                    let jwks = jwks.clone();
                    async move { axum::Json(jwks) }
                }),
            );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        FleetStub {
            port,
            issuer,
            federated_issuer,
            handle,
        }
    }

    /// A live project with one successful OIDC deploy recording `issuer`
    /// (or the federated issuer) and `subject`, fleet on `port`.
    async fn seed_project(
        pool: &SqlitePool,
        app_id: &str,
        slug: &str,
        port: u16,
        issuer: &str,
        subject: &str,
    ) {
        let cfg = crate::config::config_for_tests();
        sqlx::query(
            "INSERT INTO app (id, slug, name, user_id, status, subdomain, git_prefix, fleet_bucket, \
             listen_port, internal_port, desired_state, created_at, updated_at) \
             VALUES (?, ?, ?, 'local', 'running', ?, ?, ?, ?, 30001, 'running', \
             '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(app_id)
        .bind(slug)
        .bind(slug)
        .bind(format!("{slug}.{}", cfg.base_domain))
        .bind(format!("git/{app_id}/"))
        .bind(format!("s3://{}/fleets/{app_id}", cfg.s3_bucket))
        .bind(i64::from(port))
        .execute(pool)
        .await
        .expect("seed app");
        let deploy = crate::db::upsert_deploy(
            pool,
            None,
            app_id,
            None,
            crate::models::DeployStatus::Deploying,
            Some("abc1234"),
            "deploying\n",
        )
        .await
        .expect("deploying row");
        crate::db::upsert_deploy(
            pool,
            Some(&deploy.id),
            app_id,
            None,
            crate::models::DeployStatus::Success,
            Some("abc1234"),
            "deploy complete\n",
        )
        .await
        .expect("success row");
        sqlx::query(
            "UPDATE deploy SET workload_issuer = ?, workload_federated_issuer = ?, workload_subject = ? WHERE id = ?",
        )
        .bind(issuer)
        .bind(format!("{issuer}/federated"))
        .bind(subject)
        .bind(&deploy.id)
        .execute(pool)
        .await
        .expect("stamp identity");
    }

    async fn seed_policy(pool: &SqlitePool, project_id: &str) -> WorkloadPolicy {
        let mut conn = pool.acquire().await.expect("conn");
        let principal = ensure_workload_principal(&mut conn, project_id)
            .await
            .expect("principal");
        upsert_workload_policy(
            &mut conn,
            &NewWorkloadPolicy {
                project_id: project_id.to_string(),
                scopes: vec![Scope::ProjectDeploy],
            },
            &principal,
        )
        .await
        .expect("policy")
    }

    const SUB: &str = "worker:0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn accepts_good_es256_token_with_capped_ttl() {
        let (pool, _guard) = pool().await;
        let key = ec_key("wl-1");
        let fleet = spawn_fleet("noite-p-app1", key.jwks.clone()).await;
        seed_project(&pool, "app1", "shop", fleet.port, &fleet.issuer, SUB).await;
        seed_policy(&pool, "app1").await;
        let token = ec_mint(&key, &fleet.issuer, None);
        let (policy, claims, app_id, ttl) = run_workload_exchange(&pool, &token, AUD, now())
            .await
            .expect("exchange");
        assert_eq!(app_id, "app1");
        assert_eq!(claims.sub, SUB);
        assert_eq!(policy.project_id, "app1");
        assert_eq!(policy.scopes, vec![Scope::ProjectDeploy]);
        assert!((295..=EXCHANGE_TTL_SECS).contains(&ttl), "ttl {ttl}");
        // Full mint path like the handler: jti insert, grant, audit.
        let mut tx = crate::authority::begin_immediate(&pool).await.expect("tx");
        insert_workload_jti(&mut *tx, &claims.jti, claims.exp)
            .await
            .expect("jti");
        let (meta, bearer) = mint_workload_grant(&mut *tx, &policy, ttl)
            .await
            .expect("mint");
        assert_eq!(meta.scopes, vec![Scope::ProjectDeploy]);
        assert!(matches!(
            meta.resource,
            Resource::Project { project_id } if project_id == "app1"
        ));
        assert!(!bearer.is_empty());
        tx.commit().await.expect("commit");
        assert_eq!(
            audit_workload_outcome_for(&claims),
            format!("ok sub={SUB} jti={}", claims.jti)
        );
    }

    #[tokio::test]
    async fn accepts_good_rs256_token_and_federated_issuer() {
        let (pool, _guard) = pool().await;
        let fleet = spawn_fleet("noite-p-app1", tk::jwks_value()).await;
        seed_project(&pool, "app1", "shop", fleet.port, &fleet.issuer, SUB).await;
        seed_policy(&pool, "app1").await;
        // The federated issuer is a valid token issuer too (same keys).
        let token = rs_mint(&fleet.federated_issuer, None);
        let (_, claims, app_id, _) = run_workload_exchange(&pool, &token, AUD, now())
            .await
            .expect("exchange");
        assert_eq!((app_id.as_str(), claims.sub.as_str()), ("app1", SUB));
    }

    #[tokio::test]
    async fn ttl_caps_at_one_hour() {
        let (pool, _guard) = pool().await;
        let key = ec_key("wl-1");
        let fleet = spawn_fleet("noite-p-app1", key.jwks.clone()).await;
        seed_project(&pool, "app1", "shop", fleet.port, &fleet.issuer, SUB).await;
        seed_policy(&pool, "app1").await;
        let token = ec_mint(
            &key,
            &fleet.issuer,
            Some(serde_json::json!({"exp": now() + 7200})),
        );
        let (_, _, _, ttl) = run_workload_exchange(&pool, &token, AUD, now())
            .await
            .expect("exchange");
        assert_eq!(ttl, EXCHANGE_TTL_SECS);
    }

    #[tokio::test]
    async fn refusals_cover_every_check() {
        let (pool, _guard) = pool().await;
        let key = ec_key("wl-1");
        let fleet = spawn_fleet("noite-p-app1", key.jwks.clone()).await;
        seed_project(&pool, "app1", "shop", fleet.port, &fleet.issuer, SUB).await;
        seed_policy(&pool, "app1").await;
        let good = || ec_mint(&key, &fleet.issuer, None);
        // Unknown issuer: nothing recorded.
        assert!(run_workload_exchange(
            &pool,
            &ec_mint(&key, "https://other.example/x", None),
            AUD,
            now()
        )
        .await
        .is_err());
        // Wrong subject: not a recorded subject of the project.
        assert!(run_workload_exchange(&pool, &good(), AUD, now())
            .await
            .is_ok());
        let wrong_sub = ec_mint(
            &key,
            &fleet.issuer,
            Some(serde_json::json!({"sub": "worker:ffffffffffffffffffffffffffffffff"})),
        );
        assert!(run_workload_exchange(&pool, &wrong_sub, AUD, now())
            .await
            .is_err());
        // Wrong audience: the token names another API origin.
        let wrong_aud = ec_mint(
            &key,
            &fleet.issuer,
            Some(serde_json::json!({"aud": "https://evil.test"})),
        );
        assert_eq!(
            verify_workload_token(
                &wrong_aud,
                AUD,
                &fleet.issuer,
                &parse_jwks(&key.jwks).expect("jwks"),
                now()
            ),
            Err(VerifyError::BadAudience)
        );
        assert!(run_workload_exchange(&pool, &wrong_aud, AUD, now())
            .await
            .is_err());
        // Expired and not-yet-valid.
        let expired = ec_mint(
            &key,
            &fleet.issuer,
            Some(serde_json::json!({"exp": now() - 600})),
        );
        assert!(run_workload_exchange(&pool, &expired, AUD, now())
            .await
            .is_err());
        let future = ec_mint(
            &key,
            &fleet.issuer,
            Some(serde_json::json!({"nbf": now() + 600})),
        );
        assert!(run_workload_exchange(&pool, &future, AUD, now())
            .await
            .is_err());
        // Token expiring inside the skew still verifies but mints nothing.
        let dying = ec_mint(
            &key,
            &fleet.issuer,
            Some(serde_json::json!({"exp": now() - 30})),
        );
        assert!(verify_workload_token(
            &dying,
            AUD,
            &fleet.issuer,
            &parse_jwks(&key.jwks).expect("jwks"),
            now()
        )
        .is_ok());
        assert!(run_workload_exchange(&pool, &dying, AUD, now())
            .await
            .is_err());
        // Unknown kid and missing claims.
        let unknown_kid = ec_mint(&ec_key("wl-2"), &fleet.issuer, None);
        assert!(run_workload_exchange(&pool, &unknown_kid, AUD, now())
            .await
            .is_err());
        let no_sub = ec_mint(&key, &fleet.issuer, Some(serde_json::json!({"sub": null})));
        assert!(run_workload_exchange(&pool, &no_sub, AUD, now())
            .await
            .is_err());
        let no_jti = ec_mint(&key, &fleet.issuer, Some(serde_json::json!({"jti": null})));
        assert!(run_workload_exchange(&pool, &no_jti, AUD, now())
            .await
            .is_err());
        // Missing or hostile-shaped tokens.
        assert!(run_workload_exchange(&pool, "not-a-token", AUD, now())
            .await
            .is_err());
        assert!(run_workload_exchange(&pool, "", AUD, now()).await.is_err());
    }

    #[tokio::test]
    async fn federated_only_deploys_match_by_federated_issuer() {
        let (pool, _guard) = pool().await;
        let key = ec_key("wl-1");
        let fleet = spawn_fleet("noite-p-app1", key.jwks.clone()).await;
        seed_project(&pool, "app1", "shop", fleet.port, &fleet.issuer, SUB).await;
        // A federated-only deploy reports a null account issuer: the row
        // still matches on the federated issuer.
        sqlx::query("UPDATE deploy SET workload_issuer = NULL WHERE app_id = 'app1'")
            .execute(&pool)
            .await
            .expect("null issuer");
        let identity = live_project_identity(&pool, &fleet.federated_issuer)
            .await
            .expect("lookup")
            .expect("match");
        assert_eq!(identity.app_id, "app1");
        assert_eq!(identity.subjects, vec![SUB.to_string()]);
        assert!(live_project_identity(&pool, &fleet.issuer)
            .await
            .expect("lookup")
            .is_none());
    }

    #[tokio::test]
    async fn other_project_and_missing_policy_refuse() {
        let (pool, _guard) = pool().await;
        let key = ec_key("wl-1");
        let fleet_a = spawn_fleet("noite-p-app-a", key.jwks.clone()).await;
        let fleet_b = spawn_fleet("noite-p-app-b", key.jwks.clone()).await;
        seed_project(&pool, "app-a", "a", fleet_a.port, &fleet_a.issuer, SUB).await;
        seed_project(&pool, "app-b", "b", fleet_b.port, &fleet_b.issuer, SUB).await;
        // Policy only for A: B's token refuses (default none).
        seed_policy(&pool, "app-a").await;
        let token_b = ec_mint(&key, &fleet_b.issuer, None);
        assert!(run_workload_exchange(&pool, &token_b, AUD, now())
            .await
            .is_err());
        // And a token for an unrecorded issuer refuses before policy.
        let unknown = ec_mint(
            &key,
            "https://noite.example/_cello/oidc/accounts/noite-p-ghost",
            None,
        );
        assert!(run_workload_exchange(&pool, &unknown, AUD, now())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn replayed_jti_loses_the_race() {
        let (pool, _guard) = pool().await;
        let key = ec_key("wl-1");
        let fleet = spawn_fleet("noite-p-app1", key.jwks.clone()).await;
        seed_project(&pool, "app1", "shop", fleet.port, &fleet.issuer, SUB).await;
        let policy = seed_policy(&pool, "app1").await;
        let token = ec_mint(&key, &fleet.issuer, None);
        let (_, claims, _, ttl) = run_workload_exchange(&pool, &token, AUD, now())
            .await
            .expect("first");
        let mut tx = crate::authority::begin_immediate(&pool).await.expect("tx");
        insert_workload_jti(&mut *tx, &claims.jti, claims.exp)
            .await
            .expect("jti");
        mint_workload_grant(&mut *tx, &policy, ttl)
            .await
            .expect("mint");
        tx.commit().await.expect("commit");
        // The same token verifies again (claims still hold) but its `jti`
        // no longer inserts: the handler's transaction refuses the replay.
        let (_, again, _, _) = run_workload_exchange(&pool, &token, AUD, now())
            .await
            .expect("re-verify");
        assert_eq!(again.jti, claims.jti);
        let mut tx = crate::authority::begin_immediate(&pool).await.expect("tx");
        assert!(insert_workload_jti(&mut *tx, &again.jti, again.exp)
            .await
            .is_err());
        tx.rollback().await.expect("rollback");
    }

    #[tokio::test]
    async fn github_issuer_never_takes_the_workload_path() {
        let (pool, _guard) = pool().await;
        // Even a GitHub-shaped token fails here: routing decides by issuer
        // before this function runs, and the guard holds regardless.
        let token = tk::mint(GITHUB_ISSUER, AUD, None, None);
        assert!(run_workload_exchange(&pool, &token, AUD, now())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn loopback_mismatch_and_unreachable_fleet_fail_closed() {
        let (_pool, _guard) = pool().await;
        // Discovery reporting a different issuer than the recorded one: no
        // keys, no exchange.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let app = axum::Router::new().route(
            "/_cello/oidc/accounts/noite-p-app1/.well-known/openid-configuration",
            axum::routing::get(move || async move {
                axum::Json(serde_json::json!({
                    "issuer": "https://impostor.example/accounts/noite-p-app1",
                    "jwks_uri": "https://public.example.test/jwks.json",
                }))
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let recorded = format!("http://127.0.0.1:{port}/_cello/oidc/accounts/noite-p-app1");
        assert!(
            fetch_workload_jwks(&recorded, &format!("http://127.0.0.1:{port}"))
                .await
                .is_none()
        );
        // Nothing listening at all: also none.
        assert!(fetch_workload_jwks(&recorded, "http://127.0.0.1:1")
            .await
            .is_none());
        // And a hostile loopback base never fetches.
        assert!(
            fetch_workload_jwks(&recorded, "https://127.0.0.1:443.evil.test")
                .await
                .is_none()
        );
        assert!(fetch_workload_jwks(
            "https://x.example/_cello/oidc/accounts/../escape",
            "http://127.0.0.1:1"
        )
        .await
        .is_none());
    }

    #[test]
    fn workload_verify_rejects_alg_and_claim_abuse() {
        let key = ec_key("wl-1");
        let jwks = parse_jwks(&key.jwks).expect("jwks");
        let iss = "https://shop.example/_cello/oidc/accounts/noite-p-app1";
        assert!(verify_workload_token(&ec_mint(&key, iss, None), AUD, iss, &jwks, now()).is_ok());
        // `none`, HS256 confusion, and alg/key-type mismatches refuse before
        // any crypto runs.
        let claims = serde_json::json!({
            "iss": iss, "aud": AUD, "exp": now() + 300,
            "sub": SUB, "jti": "jti-probe",
        });
        for (header, sig) in [
            (serde_json::json!({"alg": "none", "kid": "wl-1"}), vec![]),
            (
                serde_json::json!({"alg": "HS256", "kid": "wl-1"}),
                b"fakesig".to_vec(),
            ),
            // RS256 named over a P-256 key, ES256 named over an RSA key:
            // BadAlg without a verify attempt.
            (
                serde_json::json!({"alg": "RS256", "kid": "wl-1"}),
                vec![0u8; 64],
            ),
        ] {
            let bad = tk::attach(&tk::parts(&header, &claims), &sig);
            assert_eq!(
                verify_workload_token(&bad, AUD, iss, &jwks, now()),
                Err(VerifyError::BadAlg),
                "alg abuse refuses"
            );
        }
        let es_over_rsa = tk::attach(
            &tk::parts(
                &serde_json::json!({"alg": "ES256", "kid": "test-1"}),
                &claims,
            ),
            &[0u8; 64],
        );
        assert_eq!(
            verify_workload_token(&es_over_rsa, AUD, iss, &tk::jwks_doc(), now()),
            Err(VerifyError::BadAlg)
        );
        // A flipped signature byte refuses as a bad signature.
        let token = ec_mint(&key, iss, None);
        let (body, sig) = token.rsplit_once('.').expect("sig");
        let mut raw = b64url_decode(sig).expect("sig bytes");
        raw[0] ^= 1;
        let tampered = format!("{body}.{}", b64url(&raw));
        assert_eq!(
            verify_workload_token(&tampered, AUD, iss, &jwks, now()),
            Err(VerifyError::BadSignature)
        );
        // Subject must look like a worker subject; empty jti refuses.
        let no_prefix = ec_mint(&key, iss, Some(serde_json::json!({"sub": "user:1"})));
        assert_eq!(
            verify_workload_token(&no_prefix, AUD, iss, &jwks, now()),
            Err(VerifyError::Malformed)
        );
        let empty_jti = ec_mint(&key, iss, Some(serde_json::json!({"jti": ""})));
        assert_eq!(
            verify_workload_token(&empty_jti, AUD, iss, &jwks, now()),
            Err(VerifyError::Malformed)
        );
    }

    #[test]
    fn issuer_parsing_is_strict() {
        assert_eq!(peek_issuer("a.b.c"), None);
        let token = ec_mint(&ec_key("wl-1"), "https://shop.example/i", None);
        assert_eq!(
            peek_issuer(&token).as_deref(),
            Some("https://shop.example/i")
        );
        assert_eq!(
            account_from_issuer("https://h.example/_cello/oidc/accounts/noite-p-abc"),
            Some("noite-p-abc")
        );
        assert_eq!(
            account_from_issuer("https://h.example/_cello/oidc/accounts/noite-p-abc/federated"),
            Some("noite-p-abc")
        );
        assert_eq!(account_from_issuer("https://h.example/other"), None);
        assert_eq!(
            account_from_issuer("https://h.example/_cello/oidc/accounts/../x"),
            None
        );
        assert!(valid_loopback_base("http://127.0.0.1:8080"));
        assert!(!valid_loopback_base("https://127.0.0.1:8080"));
        assert!(!valid_loopback_base("http://127.0.0.1:"));
        assert!(!valid_loopback_base("http://localhost:8080"));
        assert!(!valid_loopback_base("http://127.0.0.1:8080.evil.test/"));
    }

    #[test]
    fn workload_policy_validation() {
        let ok = NewWorkloadPolicy {
            project_id: "app1".to_string(),
            scopes: vec![Scope::ProjectDeploy],
        };
        assert!(validate_new_workload_policy(&ok).is_ok());
        assert!(validate_new_workload_policy(&NewWorkloadPolicy {
            project_id: String::new(),
            scopes: vec![Scope::ProjectDeploy],
        })
        .is_err());
        assert!(validate_new_workload_policy(&NewWorkloadPolicy {
            project_id: "app1".to_string(),
            scopes: vec![],
        })
        .is_err());
        assert!(validate_new_workload_policy(&NewWorkloadPolicy {
            project_id: "app1".to_string(),
            scopes: vec![Scope::InstanceAdmin],
        })
        .is_err());
    }

    #[tokio::test]
    async fn policy_upsert_replaces_and_preview_rows_never_match() {
        let (pool, _guard) = pool().await;
        let key = ec_key("wl-1");
        let fleet = spawn_fleet("noite-p-app1", key.jwks.clone()).await;
        seed_project(&pool, "app1", "shop", fleet.port, &fleet.issuer, SUB).await;
        let first = seed_policy(&pool, "app1").await;
        // A second registration replaces scopes instead of stacking rows.
        let mut conn = pool.acquire().await.expect("conn");
        let principal = ensure_workload_principal(&mut conn, "app1")
            .await
            .expect("principal");
        let replaced = upsert_workload_policy(
            &mut conn,
            &NewWorkloadPolicy {
                project_id: "app1".to_string(),
                scopes: vec![Scope::ProjectRead, Scope::ProjectDataRead],
            },
            &principal,
        )
        .await
        .expect("replace");
        assert_eq!(replaced.id, first.id);
        assert_eq!(
            replaced.scopes,
            vec![Scope::ProjectRead, Scope::ProjectDataRead]
        );
        assert_eq!(list_workload_policies(&pool).await.expect("list").len(), 1);
        assert!(delete_workload_policy(&mut conn, &first.id)
            .await
            .expect("delete"));
        assert!(workload_policy_for_project(&pool, "app1")
            .await
            .expect("lookup")
            .is_none());
        // A preview deploy recording the same issuer never matches: the
        // lookup is production-only.
        sqlx::query(
            "INSERT INTO environment (id, app_id, label, kind, git_ref, fleet_bucket, created_at, updated_at) \
             VALUES ('env1', 'app1', 'pr-1', 'branch', 'refs/heads/pr-1', 's3://noite/envs/shop/pr-1', \
             '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .execute(&pool)
        .await
        .expect("env");
        sqlx::query(
            "INSERT INTO deploy (id, app_id, environment_id, status, created_at, updated_at, \
             workload_issuer, workload_federated_issuer, workload_subject) \
             VALUES ('dep-env', 'app1', 'env1', 'success', '2026-01-02T00:00:00.000Z', \
             '2026-01-02T00:00:00.000Z', ?, ?, ?)",
        )
        .bind(&fleet.issuer)
        .bind(&fleet.federated_issuer)
        .bind(SUB)
        .execute(&pool)
        .await
        .expect("preview deploy");
        sqlx::query("DELETE FROM deploy WHERE environment_id IS NULL")
            .execute(&pool)
            .await
            .expect("drop prod rows");
        assert!(live_project_identity(&pool, &fleet.issuer)
            .await
            .expect("lookup")
            .is_none());
    }
}
