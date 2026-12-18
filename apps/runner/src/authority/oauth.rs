//! OAuth 2.1 authorization-server stores (stack spec §4.4): clients, codes,
//! refresh families, consents, CIMD cache — plus the pure validation
//! primitives (PKCE, redirect matching, SSRF host guard).
//!
//! Split of duties with `api::farol_oauth` (handlers + pages + CIMD fetch):
//! everything here is synchronous SQLite plus pure byte checks, so the
//! handlers stay thin and the rules stay unit-testable without HTTP.

use sqlx::{SqliteConnection, SqlitePool};

use super::{bearer_digest, Resource};
use crate::models::{new_id, now_iso};

/// Authorization codes live 10 minutes: long enough for the browser hop,
/// short enough that a leaked code is likely dead.
pub const CODE_TTL_SECS: i64 = 600;
/// Access tokens are 15-minute grants on exactly one resource.
pub const ACCESS_TTL_SECS: i64 = 15 * 60;
/// Refresh tokens rotate on each use; each rotation renews a 30-day
/// sliding expiry on the successor (a family used at least every 30 days
/// stays live until revoked or reused).
pub const REFRESH_TTL_SECS: i64 = 30 * 86400;
/// The scope that asks for a refresh token. Not a [`Scope`]: it never
/// reaches a grant row, it gates refresh issuance at the token endpoint
/// and is stored as the offline-approval marker in `oauth_consent.scopes`.
pub const OFFLINE_SCOPE: &str = "offline_access";
/// Pre-known first-party client: trusted without a CIMD fetch.
pub const FIRST_PARTY_CLIENT_ID: &str = "https://app.noite.now";
/// CIMD documents cache for an hour; negative results for five minutes.
pub const CIMD_CACHE_TTL_SECS: i64 = 3600;
pub const CIMD_NEG_CACHE_TTL_SECS: i64 = 300;
/// Largest CIMD document accepted (64 KiB): big enough for any real
/// metadata, small enough to bound abuse.
pub const CIMD_MAX_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Clients
// ---------------------------------------------------------------------------

/// A client the authorize endpoint resolved. Pre-known and CIMD clients
/// need no database row — their `client_id` URL is the identity.
#[derive(Debug, Clone)]
pub struct ResolvedClient {
    pub id: String,
    pub display: String,
    pub redirect_uris: Vec<String>,
    pub allow_refresh: bool,
}

/// The pre-known first-party console: same-origin redirects only. It may
/// request `offline_access` for a rotating 30-day refresh family (the
/// console server keeps the tokens server-side).
pub fn first_party_client() -> ResolvedClient {
    ResolvedClient {
        id: FIRST_PARTY_CLIENT_ID.to_string(),
        display: "Noite Console".to_string(),
        redirect_uris: vec!["https://app.noite.now/oauth/callback".to_string()],
        allow_refresh: true,
    }
}

/// Localhost dev client: any loopback host and port validates (the OS
/// assigns the native client's port, so pinning it would break every
/// restart), but the path is pinned to `/oauth/callback`. Refresh is enabled
/// only when the runner's public origin is loopback (dev/local installs).
pub const DEV_CLIENT_ID: &str = "http://localhost";

pub fn dev_client(allow_refresh: bool) -> ResolvedClient {
    ResolvedClient {
        id: DEV_CLIENT_ID.to_string(),
        display: "Localhost dev dashboard".to_string(),
        redirect_uris: Vec::new(),
        allow_refresh,
    }
}

/// Whether `candidate` is a usable redirect for `client`: registered-set
/// match, except the dev client which accepts any loopback host/port on the
/// pinned `/oauth/callback` path.
pub fn redirect_ok_for(client: &ResolvedClient, candidate: &str) -> bool {
    if redirect_matches(&client.redirect_uris, candidate) {
        return true;
    }
    client.id == DEV_CLIENT_ID
        && matches!(
            parse_redirect_uri(candidate),
            Some(RedirectUri::Loopback { path, .. }) if path == "/oauth/callback"
        )
}

/// A dynamically registered public client (RFC 7591): no secret, exact
/// redirect matching, refresh allowed (the user still consents to
/// `offline_access` per authorize).
#[derive(Debug, Clone)]
pub struct NewClient {
    pub redirect_uris: Vec<String>,
    pub name: String,
}

pub async fn create_client<'e, E>(executor: E, client: &NewClient) -> Result<String, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let id = format!("nc_{}", new_id().replace('-', ""));
    let now = now_iso();
    sqlx::query(
        "INSERT INTO oauth_client (id, redirect_uris, name, allow_refresh, created_at) \
         VALUES (?, ?, ?, 1, ?)",
    )
    .bind(&id)
    .bind(serde_json::json!(client.redirect_uris).to_string())
    .bind(&client.name)
    .bind(&now)
    .execute(executor)
    .await?;
    Ok(id)
}

pub async fn registered_client(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<ResolvedClient>, sqlx::Error> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT redirect_uris, name FROM oauth_client WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(uris_json, name)| {
        let redirect_uris: Vec<String> = serde_json::from_str(&uris_json).unwrap_or_default();
        ResolvedClient {
            id: id.to_string(),
            display: if name.is_empty() {
                format!("Registered client {id}")
            } else {
                name
            },
            redirect_uris,
            allow_refresh: true,
        }
    }))
}

// ---------------------------------------------------------------------------
// Redirect URIs
// ---------------------------------------------------------------------------

/// A validated redirect URI. HTTPS matches exactly; loopback HTTP matches
/// scheme + host + path (+ query) with a flexible port (RFC 8252: the OS
/// assigns the native client's port, so pinning it would break every
/// restart).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedirectUri {
    Https(String),
    Loopback { host: String, path: String },
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// Parse + validate a redirect URI as registered or requested. Rejects
/// anything that is not exact-https or loopback-http: no custom schemes,
/// no embedded userinfo, no host that is neither `https` nor loopback.
pub fn parse_redirect_uri(raw: &str) -> Option<RedirectUri> {
    if raw.len() > 2048 || raw.is_empty() {
        return None;
    }
    let url = reqwest::Url::parse(raw).ok()?;
    if url.username() != "" || url.password().is_some() {
        return None;
    }
    if url.fragment().is_some() {
        return None;
    }
    match url.scheme() {
        "https" => {
            if url.port().is_some() {
                return None;
            }
            Some(RedirectUri::Https(url.as_str().to_string()))
        }
        "http" => {
            let host = url.host_str()?.to_lowercase();
            if !is_loopback_host(&host) {
                return None;
            }
            let mut path = url.path().to_string();
            if path.is_empty() {
                path.push('/');
            }
            let full = match url.query() {
                Some(q) => format!("{path}?{q}"),
                None => path,
            };
            Some(RedirectUri::Loopback { host, path: full })
        }
        _ => None,
    }
}

/// The candidate redirect must match a registered one: exact string for
/// https, scheme + host + path for loopback (port-flexible).
pub fn redirect_matches(registered: &[String], candidate: &str) -> bool {
    let Some(want) = parse_redirect_uri(candidate) else {
        return false;
    };
    match want {
        RedirectUri::Https(_) => registered.iter().any(|r| r == candidate),
        RedirectUri::Loopback { .. } => registered
            .iter()
            .any(|r| matches!(parse_redirect_uri(r), Some(got) if got == want)),
    }
}

/// The CSP `form-action` source for a validated redirect URI: the origin
/// alone (`https://host` or `http://host:port`). The consent form's POST
/// 302-redirects to this origin, and Chromium enforces `form-action` on
/// that redirect hop too — `'self'` alone aborts every authorization whose
/// client lives elsewhere (hosted dashboard, loopback native client). Call
/// only with a URI that already passed registration matching; `None`
/// otherwise, and the caller must fail closed.
pub fn redirect_origin(raw: &str) -> Option<String> {
    parse_redirect_uri(raw)?;
    let url = reqwest::Url::parse(raw).ok()?;
    let host = url.host_str()?;
    match url.scheme() {
        "https" => Some(format!("https://{host}")),
        "http" => match url.port() {
            Some(port) => Some(format!("http://{host}:{port}")),
            None => Some(format!("http://{host}")),
        },
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// PKCE (RFC 7636, S256 only)
// ---------------------------------------------------------------------------

/// `code_challenge == BASE64URL(SHA256(code_verifier))`, S256 only. The
/// verifier charset and length are checked first so a malformed verifier
/// cannot reach the hash.
pub fn pkce_s256_ok(verifier: &str, challenge: &str) -> bool {
    if verifier.len() < 43
        || verifier.len() > 128
        || !verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b))
    {
        return false;
    }
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest) == challenge
}

/// The authorize-time shape check: S256 only (RFC 7636 `plain` is rejected
/// outright), challenge present and base64url-shaped. The cryptographic
/// binding check stays in [`pkce_s256_ok`] at the token endpoint.
pub fn pkce_shapes_ok(challenge: &str, method: Option<&str>) -> bool {
    if method != Some("S256") {
        return false;
    }
    !challenge.is_empty()
        && challenge.len() <= 128
        && challenge
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Alias that reads as the token-endpoint step: the presented verifier must
/// reproduce the claimed S256 challenge.
pub fn pkce_verify(verifier: &str, challenge: &str) -> bool {
    pkce_s256_ok(verifier, challenge)
}

// ---------------------------------------------------------------------------
// SSRF guard for CIMD fetches (+ strict redirect validation)
// ---------------------------------------------------------------------------

/// True when every resolved IP is globally routable. Loopback, private
/// (RFC 1918 plus CGNAT, where tailnets live), link-local, multicast,
/// test/benchmark ranges, and the unspecified address all fail: a CIMD
/// `client_id` pointing at instance metadata, the loopback runner, or the
/// tailnet must never be fetched. Explicit octet/segment matching instead
/// of `is_global`-style helpers so the rule holds on any toolchain.
pub fn ips_are_public(ips: &[std::net::IpAddr]) -> bool {
    fn v4_public(o: &[u8; 4]) -> bool {
        if o[0] == 0 || o[0] == 127 {
            return false;
        }
        if o[0] == 10 {
            return false;
        }
        if o[0] == 172 && (o[1] & 0xf0) == 16 {
            return false;
        }
        if o[0] == 192 && o[1] == 168 {
            return false;
        }
        if o[0] == 100 && (o[1] & 0xc0) == 64 {
            return false;
        }
        if o[0] == 169 && o[1] == 254 {
            return false;
        }
        if o[0] == 192 && o[1] == 0 && o[2] == 2 {
            return false;
        }
        if o[0] == 198 && o[1] == 51 && o[2] == 100 {
            return false;
        }
        if o[0] == 203 && o[1] == 0 && o[2] == 113 {
            return false;
        }
        if o[0] == 198 && (o[1] & 0xfe) == 18 {
            return false;
        }
        if o[0] == 192 && o[1] == 0 && o[2] == 0 {
            return false;
        }
        if o[0] >= 224 {
            return false;
        }
        true
    }
    fn v6_public(s: &[u16; 8]) -> bool {
        if s == &[0, 0, 0, 0, 0, 0, 0, 0] || s == &[0, 0, 0, 0, 0, 0, 0, 1] {
            return false;
        }
        // IPv4-mapped and NAT64 forms embed an IPv4 address: judge that.
        if s[0] == 0
            && s[1] == 0
            && s[2] == 0
            && s[3] == 0
            && s[4] == 0
            && (s[5] == 0 || s[5] == 0xffff)
        {
            let o = [
                (s[6] >> 8) as u8,
                (s[6] & 0xff) as u8,
                (s[7] >> 8) as u8,
                (s[7] & 0xff) as u8,
            ];
            return v4_public(&o);
        }
        if (s[0] & 0xfe00) == 0xfc00 {
            return false;
        }
        if (s[0] & 0xffc0) == 0xfe80 {
            return false;
        }
        if (s[0] & 0xff00) == 0xff00 {
            return false;
        }
        if s[0] == 0x2001 && s[1] == 0x0db8 {
            return false;
        }
        true
    }
    !ips.is_empty()
        && ips.iter().all(|ip| match ip.to_canonical() {
            std::net::IpAddr::V4(v4) => v4_public(&v4.octets()),
            std::net::IpAddr::V6(v6) => v6_public(&v6.segments()),
        })
}

/// Canonicalize a CIMD `client_id` URL before it touches the cache, the
/// network, or a consent row: `https` only, no userinfo or fragment, host
/// lowercased, default `:443` stripped, IP literals refused. `EXAMPLE.com`
/// and `example.com` then share one cache entry, one consent row, and one
/// audit identity instead of fetching twice.
pub fn normalize_cimd_url(raw: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(raw).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.fragment().is_some() {
        return None;
    }
    let host = url.host_str()?.to_lowercase();
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host);
    if bare.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    url.set_host(Some(&host)).ok()?;
    if url.port() == Some(443) {
        url.set_port(None).ok()?;
    }
    Some(url.as_str().to_string())
}

// ---------------------------------------------------------------------------
// CIMD documents
// ---------------------------------------------------------------------------

/// The subset of a Client ID Metadata Document the runner honors:
/// redirect targets plus a display name. Everything else is ignored.
#[derive(Debug, Clone)]
pub struct ClientDoc {
    pub redirect_uris: Vec<String>,
    pub client_name: String,
}

/// Validate a fetched CIMD body. Every `redirect_uris` entry must parse
/// under [`parse_redirect_uri`]; at least one must be present.
pub fn parse_client_doc(value: &serde_json::Value) -> Result<ClientDoc, &'static str> {
    let uris = value
        .get("redirect_uris")
        .and_then(|v| v.as_array())
        .ok_or("missing redirect_uris")?;
    if uris.is_empty() {
        return Err("empty redirect_uris");
    }
    let mut redirect_uris = Vec::with_capacity(uris.len());
    for uri in uris {
        let s = uri.as_str().ok_or("non-string redirect_uri")?;
        if parse_redirect_uri(s).is_none() {
            return Err("bad redirect_uri");
        }
        redirect_uris.push(s.to_string());
    }
    let client_name = value
        .get("client_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(128)
        .collect();
    Ok(ClientDoc {
        redirect_uris,
        client_name,
    })
}

/// A cached CIMD fetch: `Some(doc)` positive, `None` a live negative
/// entry. Returns `None` on miss or expiry.
pub async fn cimd_cached(
    pool: &SqlitePool,
    client_url: &str,
) -> Result<Option<Option<ClientDoc>>, sqlx::Error> {
    let now_unix = chrono::Utc::now().timestamp();
    let row: Option<(Option<String>, String)> =
        sqlx::query_as("SELECT document, fetched_at FROM oauth_cimd_cache WHERE client_url = ?")
            .bind(client_url)
            .fetch_optional(pool)
            .await?;
    let Some((document, fetched_at)) = row else {
        return Ok(None);
    };
    let age = chrono::DateTime::parse_from_rfc3339(&fetched_at)
        .map(|dt| now_unix - dt.timestamp())
        .unwrap_or(i64::MAX);
    let ttl = if document.is_some() {
        CIMD_CACHE_TTL_SECS
    } else {
        CIMD_NEG_CACHE_TTL_SECS
    };
    if age > ttl {
        return Ok(None);
    }
    match document {
        None => Ok(Some(None)),
        Some(doc) => {
            let value: serde_json::Value = serde_json::from_str(&doc)
                .map_err(|_| sqlx::Error::Decode("cached CIMD is not JSON".into()))?;
            parse_client_doc(&value)
                .map(|doc| Some(Some(doc)))
                .map_err(|_| sqlx::Error::Decode("cached CIMD failed validation".into()))
        }
    }
}

pub async fn cimd_store<'e, E>(
    executor: E,
    client_url: &str,
    document: Option<&serde_json::Value>,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let now_iso = now_iso();
    let doc = document.map(|v| v.to_string());
    sqlx::query(
        "INSERT INTO oauth_cimd_cache (client_url, document, fetched_at) VALUES (?, ?, ?) \
         ON CONFLICT(client_url) DO UPDATE SET document = excluded.document, fetched_at = excluded.fetched_at",
    )
    .bind(client_url)
    .bind(doc)
    .bind(now_iso)
    .execute(executor)
    .await?;
    Ok(())
}
// ---------------------------------------------------------------------------
// Authorization codes
// ---------------------------------------------------------------------------

/// What [`issue_code`] stores. Scopes are the granted (narrowed) set;
/// `offline_access`, if present, lives here too so the token endpoint
/// knows whether a refresh token is owed.
pub struct NewCode {
    pub client_id: String,
    pub principal_id: String,
    pub redirect_uri: String,
    pub challenge: String,
    pub scopes: Vec<String>,
    pub resource: Resource,
    /// Passkey assertion time of the operator session that authorized the
    /// code, in Unix seconds.
    pub auth_time: i64,
}

/// A claimed code: everything the token endpoint needs, freshly read
/// inside the claiming transaction.
#[derive(Debug, PartialEq)]
pub struct CodeView {
    pub principal_id: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub challenge: String,
    pub scopes: Vec<String>,
    pub resource: Resource,
    pub auth_time: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimError {
    Unknown,
    Consumed,
    Expired,
}

/// Mint an authorization code: one atomic INSERT, bearer shown once.
/// Codes ride the `oc_` prefix so a leaked value is recognizable in logs
/// without being searchable.
pub async fn issue_code<'e, E>(executor: E, code: &NewCode) -> Result<String, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let bytes: [u8; 32] = rand::random();
    let value = format!("oc_{}", URL_SAFE_NO_PAD.encode(bytes));
    let digest = bearer_digest(&value);
    let (resource_type, project_id, target_id) = code.resource.parts();
    let now = now_iso();
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(CODE_TTL_SECS)).to_rfc3339();
    sqlx::query(
        "INSERT INTO oauth_code (id, code_digest, client_id, principal_id, redirect_uri, \
         challenge, scopes, resource_type, project_id, target_id, auth_time, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id())
    .bind(&digest)
    .bind(&code.client_id)
    .bind(&code.principal_id)
    .bind(&code.redirect_uri)
    .bind(&code.challenge)
    .bind(serde_json::json!(code.scopes).to_string())
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(code.auth_time)
    .bind(&now)
    .bind(&expires)
    .execute(executor)
    .await?;
    Ok(value)
}

/// Claim a code for redemption: one atomic `UPDATE ... WHERE live`.
/// Concurrent redeems race to one winner; the loser reads consumed.
/// A claimed-code row: principal, client, redirect, challenge, scope words,
/// resource triple, creation and expiry stamps.
type ClaimedRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    i64,
);

/// A joined refresh row: family and grant columns, expiry, consumption,
/// bound client, owner, and family revocation stamp.
type RefreshRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    i64,
);

/// The caller validates client binding, redirect equality, expiry, and
/// PKCE against the returned view; a post-claim refusal burns the code
/// (fail closed — the user re-authorizes).
pub async fn claim_code(conn: &mut SqliteConnection, code: &str) -> Result<CodeView, ClaimError> {
    let digest = bearer_digest(code.trim());
    let claimed: Option<ClaimedRow> = sqlx::query_as(
        "UPDATE oauth_code SET consumed_at = ? WHERE code_digest = ? AND consumed_at IS NULL \
         RETURNING principal_id, client_id, redirect_uri, challenge, scopes, resource_type, \
         project_id, target_id, expires_at, auth_time",
    )
    .bind(now_iso())
    .bind(&digest)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| ClaimError::Unknown)?;
    let Some((
        principal_id,
        client_id,
        redirect_uri,
        challenge,
        scopes_json,
        resource_type,
        project_id,
        target_id,
        expires_at,
        auth_time,
    )) = claimed
    else {
        // Unknown digest, or the winning redeemer already consumed it.
        // Distinguish cheaply for the audit trail (no oracle: both read
        // as invalid_grant at the endpoint).
        let live: Option<bool> = sqlx::query_scalar(
            "SELECT consumed_at IS NOT NULL FROM oauth_code WHERE code_digest = ?",
        )
        .bind(&digest)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| ClaimError::Unknown)?;
        return Err(if live == Some(true) {
            ClaimError::Consumed
        } else {
            ClaimError::Unknown
        });
    };
    if expires_at < now_iso() {
        return Err(ClaimError::Expired);
    }
    let resource =
        Resource::read(&resource_type, project_id, target_id).ok_or(ClaimError::Unknown)?;
    let scopes: Vec<String> = serde_json::from_str(&scopes_json).unwrap_or_default();
    Ok(CodeView {
        principal_id,
        client_id,
        redirect_uri,
        challenge,
        scopes,
        resource,
        auth_time,
    })
}

// ---------------------------------------------------------------------------
// Refresh families (rotation + reuse-kill)
// ---------------------------------------------------------------------------

/// What [`mint_refresh_family`] stores alongside the token.
pub struct NewRefresh {
    pub client_id: String,
    pub principal_id: String,
    pub scopes: Vec<String>,
    pub resource: Resource,
    /// Original passkey assertion time, in Unix seconds; preserved across
    /// every refresh rotation in the family.
    pub auth_time: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshError {
    Unknown,
    Expired,
    /// A consumed (non-latest) token was presented: the whole family is
    /// now revoked. The endpoint reports `invalid_grant` either way.
    Reused,
    Revoked,
    WrongClient,
}

/// A consumed refresh row: what it carried. The handler mints the
/// rotation successor through [`mint_refresh_in_family`] with the effective
/// (possibly narrowed) scopes, so consume and mint stay separate steps in
/// the caller's transaction.
#[derive(Debug, PartialEq)]
pub struct RefreshUse {
    pub family_id: String,
    pub principal_id: String,
    pub client_id: String,
    pub scopes: Vec<String>,
    pub resource: Resource,
    pub auth_time: i64,
}

fn refresh_value() -> (String, String) {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let bytes: [u8; 32] = rand::random();
    let value = format!("rt_{}", URL_SAFE_NO_PAD.encode(bytes));
    let digest = bearer_digest(&value);
    (value, digest)
}

/// Mint a refresh family: the family row plus its first live token, in
/// the caller's transaction.
pub async fn mint_refresh_family(
    conn: &mut SqliteConnection,
    refresh: &NewRefresh,
) -> Result<(String, String), sqlx::Error> {
    let family_id = format!("rf_{}", new_id().replace('-', ""));
    let now = now_iso();
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(REFRESH_TTL_SECS)).to_rfc3339();
    let (value, digest) = refresh_value();
    sqlx::query(
        "INSERT INTO oauth_refresh_family \
         (family_id, client_id, principal_id, auth_time, created_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&family_id)
    .bind(&refresh.client_id)
    .bind(&refresh.principal_id)
    .bind(refresh.auth_time)
    .bind(&now)
    .execute(&mut *conn)
    .await?;
    insert_refresh_row(conn, &family_id, &digest, refresh, &now, &expires).await?;
    Ok((family_id, value))
}

async fn insert_refresh_row(
    conn: &mut SqliteConnection,
    family_id: &str,
    digest: &str,
    refresh: &NewRefresh,
    now: &str,
    expires: &str,
) -> Result<(), sqlx::Error> {
    let (resource_type, project_id, target_id) = refresh.resource.parts();
    sqlx::query(
        "INSERT INTO oauth_refresh (id, family_id, token_digest, scopes, resource_type, \
         project_id, target_id, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id())
    .bind(family_id)
    .bind(digest)
    .bind(serde_json::json!(refresh.scopes).to_string())
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(now)
    .bind(expires)
    .execute(conn)
    .await?;
    Ok(())
}

/// Consume a refresh token: the single-flight consuming UPDATE wins, so a
/// concurrent second presentation loses and reads as reuse. Presenting an
/// already-consumed row means the token leaked and was replayed: the whole
/// family is revoked instead and the endpoint reports `invalid_grant`
/// either way. The caller mints the successor with
/// [`mint_refresh_in_family`] in the same transaction.
pub async fn use_refresh(
    conn: &mut SqliteConnection,
    token: &str,
    client_id: &str,
) -> Result<RefreshUse, RefreshError> {
    let digest = bearer_digest(token.trim());
    let row: Option<RefreshRow> = sqlx::query_as(
        "SELECT r.family_id, r.scopes, r.resource_type, r.project_id, r.target_id, \
         r.expires_at, r.consumed_at, f.client_id, f.principal_id, f.revoked_at, f.auth_time \
         FROM oauth_refresh r JOIN oauth_refresh_family f \
         ON f.family_id = r.family_id WHERE r.token_digest = ?",
    )
    .bind(&digest)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| RefreshError::Unknown)?;
    let Some((
        family_id,
        scopes_json,
        resource_type,
        project_id,
        target_id,
        expires_at,
        consumed_at,
        bound_client,
        principal_id,
        family_revoked,
        auth_time,
    )) = row
    else {
        return Err(RefreshError::Unknown);
    };
    if family_revoked.is_some() {
        return Err(RefreshError::Revoked);
    }
    if bound_client != client_id {
        // Another client's token: fail closed without touching the
        // victim family (killing it would hand the prover a DoS).
        return Err(RefreshError::WrongClient);
    }
    if consumed_at.is_some() {
        // Reuse of a rotated-out token: burn the family, audit upstream.
        sqlx::query("UPDATE oauth_refresh_family SET revoked_at = ? WHERE family_id = ?")
            .bind(now_iso())
            .bind(&family_id)
            .execute(&mut *conn)
            .await
            .map_err(|_| RefreshError::Unknown)?;
        return Err(RefreshError::Reused);
    }
    if expires_at < now_iso() {
        return Err(RefreshError::Expired);
    }
    let claimed: Option<bool> = sqlx::query_scalar(
        "UPDATE oauth_refresh SET consumed_at = ? WHERE token_digest = ? AND consumed_at IS NULL \
         RETURNING true",
    )
    .bind(now_iso())
    .bind(&digest)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| RefreshError::Unknown)?;
    if claimed != Some(true) {
        // Lost the race with a concurrent rotation of this same row:
        // treat as reuse — the family may already be compromised.
        sqlx::query("UPDATE oauth_refresh_family SET revoked_at = ? WHERE family_id = ?")
            .bind(now_iso())
            .bind(&family_id)
            .execute(&mut *conn)
            .await
            .map_err(|_| RefreshError::Unknown)?;
        return Err(RefreshError::Reused);
    }
    let resource =
        Resource::read(&resource_type, project_id, target_id).ok_or(RefreshError::Unknown)?;
    let scopes: Vec<String> = serde_json::from_str(&scopes_json).unwrap_or_default();
    Ok(RefreshUse {
        family_id,
        principal_id,
        client_id: client_id.to_string(),
        scopes,
        resource,
        auth_time,
    })
}

/// Mint the next token in a live family: the rotation successor. The caller
/// consumed the presented row through [`use_refresh`] in the same
/// transaction, so the family write lock is already held.
pub async fn mint_refresh_in_family(
    conn: &mut SqliteConnection,
    family_id: &str,
    refresh: &NewRefresh,
) -> Result<(String, String), sqlx::Error> {
    let live: Option<bool> = sqlx::query_scalar(
        "SELECT revoked_at IS NULL FROM oauth_refresh_family WHERE family_id = ?",
    )
    .bind(family_id)
    .fetch_optional(&mut *conn)
    .await?;
    if live != Some(true) {
        return Err(sqlx::Error::RowNotFound);
    }
    let now = now_iso();
    let expires = (chrono::Utc::now() + chrono::Duration::seconds(REFRESH_TTL_SECS)).to_rfc3339();
    let (value, digest) = refresh_value();
    insert_refresh_row(conn, family_id, &digest, refresh, &now, &expires).await?;
    Ok((family_id.to_string(), value))
}

/// Who owns the family holding this token digest: the revocation endpoint's
/// audit attribution. Live tokens and dead ones resolve alike (revocation
/// is idempotent); unknown digests resolve to nothing.
pub async fn refresh_owner(
    conn: &mut SqliteConnection,
    digest: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.family_id, f.principal_id FROM oauth_refresh r          JOIN oauth_refresh_family f ON f.family_id = r.family_id          WHERE r.token_digest = ?",
    )
    .bind(digest)
    .fetch_optional(conn)
    .await
}

/// Revoke a family by one of its tokens (RFC 7009): the family row dies;
/// every member stops. Unknown tokens still answer success upstream.
pub async fn revoke_refresh_family(
    conn: &mut SqliteConnection,
    token: &str,
) -> Result<bool, sqlx::Error> {
    let digest = bearer_digest(token.trim());
    let family: Option<String> =
        sqlx::query_scalar("SELECT family_id FROM oauth_refresh WHERE token_digest = ?")
            .bind(&digest)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(family_id) = family else {
        return Ok(false);
    };
    let done = sqlx::query(
        "UPDATE oauth_refresh_family SET revoked_at = ? WHERE family_id = ? AND revoked_at IS NULL",
    )
    .bind(now_iso())
    .bind(&family_id)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Revoke every live refresh family of one principal: entitlement
/// revocation and principal disable call this in the same transaction so a
/// refresh family never outlives the standing that justified it.
pub async fn revoke_principal_refresh_families(
    conn: &mut SqliteConnection,
    principal_id: &str,
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE oauth_refresh_family SET revoked_at = ? WHERE principal_id = ? AND revoked_at IS NULL",
    )
    .bind(now_iso())
    .bind(principal_id)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

// ---------------------------------------------------------------------------
// Consents
// ---------------------------------------------------------------------------

/// What the human approved for (principal, client): scopes plus the
/// resource they range over.
pub struct ConsentView {
    pub scopes: Vec<String>,
    pub resource: Resource,
}

/// Record (or replace) consent after an interactive approval.
pub async fn record_consent<'e, E>(
    executor: E,
    principal_id: &str,
    client_id: &str,
    scopes: &[String],
    resource: &Resource,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let (resource_type, project_id, target_id) = resource.parts();
    sqlx::query(
        "INSERT INTO oauth_consent (principal_id, client_id, scopes, resource_type, \
         project_id, target_id, granted_at) VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(principal_id, client_id) DO UPDATE SET scopes = excluded.scopes, \
         resource_type = excluded.resource_type, project_id = excluded.project_id, \
         target_id = excluded.target_id, granted_at = excluded.granted_at",
    )
    .bind(principal_id)
    .bind(client_id)
    .bind(serde_json::json!(scopes).to_string())
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(now_iso())
    .execute(executor)
    .await?;
    Ok(())
}

pub async fn find_consent(
    pool: &SqlitePool,
    principal_id: &str,
    client_id: &str,
) -> Result<Option<ConsentView>, sqlx::Error> {
    let row: Option<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT scopes, resource_type, project_id, target_id FROM oauth_consent \
         WHERE principal_id = ? AND client_id = ?",
    )
    .bind(principal_id)
    .bind(client_id)
    .fetch_optional(pool)
    .await?;
    Ok(
        row.and_then(|(scopes_json, resource_type, project_id, target_id)| {
            Some(ConsentView {
                scopes: serde_json::from_str(&scopes_json).unwrap_or_default(),
                resource: Resource::read(&resource_type, project_id, target_id)?,
            })
        }),
    )
}

/// `prompt=none` may re-issue only when the request fits inside stored
/// consent: every requested scope already granted, same resource, and
/// `offline_access` approved whenever the request asks for it.
pub fn consent_covers(
    consent: &ConsentView,
    scopes: &[String],
    resource: &Resource,
    offline: bool,
) -> bool {
    let (wanted_type, wanted_project, wanted_target) = resource.parts();
    let (got_type, got_project, got_target) = consent.resource.parts();
    if (wanted_type, wanted_project, wanted_target) != (got_type, got_project, got_target) {
        return false;
    }
    if offline && !consent.scopes.iter().any(|g| g == OFFLINE_SCOPE) {
        return false;
    }
    scopes.iter().all(|s| consent.scopes.iter().any(|g| g == s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::create_principal;
    use crate::db::connect;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-authority-oauth");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (connect(&url).await.expect("connect"), guard)
    }

    /// PKCE S256: the RFC 7636 appendix-B vector verifies; wrong
    /// verifiers, short secrets, and non-S256 shapes refuse.
    #[test]
    fn pkce_s256_matches_rfc_vector() {
        assert!(pkce_s256_ok(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        ));
        assert!(!pkce_s256_ok(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            "wrong"
        ));
        assert!(!pkce_s256_ok(
            "short",
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        ));
        assert!(!pkce_s256_ok(
            "has space in it and is otherwise long enough to pass length",
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        ));
    }

    /// Redirect matching: exact https, loopback with flexible port, and
    /// a hostile spread that must never match.
    #[test]
    fn redirect_matching_rules() {
        let registered = vec![
            "https://app.noite.now/callback".to_string(),
            "http://127.0.0.1:9100/native".to_string(),
        ];
        assert!(redirect_matches(
            &registered,
            "https://app.noite.now/callback"
        ));
        assert!(!redirect_matches(
            &registered,
            "https://app.noite.now/other"
        ));
        assert!(!redirect_matches(
            &registered,
            "http://app.noite.now/callback"
        ));
        assert!(!redirect_matches(
            &registered,
            "https://app.noite.now:8443/callback"
        ));
        assert!(redirect_matches(
            &registered,
            "http://127.0.0.1:9100/native"
        ));
        // Native clients get ephemeral ports (RFC 8252): the port floats.
        assert!(redirect_matches(
            &registered,
            "http://127.0.0.1:54321/native"
        ));
        assert!(!redirect_matches(
            &registered,
            "http://127.0.0.1:9100/other"
        ));
        assert!(!redirect_matches(&registered, "https://evil.com/callback"));
        assert!(!redirect_matches(
            &registered,
            "https://app.noite.now.evil.com/callback"
        ));
        assert!(!redirect_matches(
            &registered,
            "https://app.noite.now/callback#frag"
        ));
        assert!(!redirect_matches(
            &registered,
            "https://user@app.noite.now/callback"
        ));
        assert!(!redirect_matches(
            &registered,
            "https://app.noite.now/callback/.."
        ));
        assert!(!redirect_matches(&registered, ""));
        assert!(parse_redirect_uri("http://localhost:1234/a?b=c").is_some());
        assert!(parse_redirect_uri("custom://scheme/x").is_none());
    }

    /// SSRF guard: only globally routable IPs pass; literals never even
    /// reach DNS.
    #[test]
    fn ssrf_guard_blocks_non_public() {
        use std::net::IpAddr;
        let ip = |s: &str| s.parse::<IpAddr>().expect("ip");
        assert!(ips_are_public(&[ip("8.8.8.8"), ip("1.1.1.1")]));
        assert!(!ips_are_public(&[]));
        for bad in [
            "127.0.0.1",
            "::1",
            "10.0.0.8",
            "172.16.0.9",
            "192.168.1.1",
            "169.254.169.254",
            "224.0.0.1",
            "0.0.0.0",
        ] {
            assert!(!ips_are_public(&[ip("8.8.8.8"), ip(bad)]), "{bad}");
        }
        assert_eq!(
            normalize_cimd_url("https://client.example/meta"),
            Some("https://client.example/meta".to_string())
        );
        assert!(normalize_cimd_url("http://client.example/meta").is_none());
        assert!(normalize_cimd_url("https://127.0.0.1/meta").is_none());
        assert!(normalize_cimd_url("https://[::1]/meta").is_none());
    }

    /// CIMD bodies: redirect list mandatory and validated, name capped.
    #[test]
    fn client_doc_validation() {
        let good = serde_json::json!({
            "redirect_uris": ["https://client.example/cb", "http://127.0.0.1:9000/n"],
            "client_name": "Example",
        });
        let doc = parse_client_doc(&good).expect("valid");
        assert_eq!(doc.redirect_uris.len(), 2);
        assert_eq!(doc.client_name, "Example");
        assert!(parse_client_doc(&serde_json::json!({})).is_err());
        assert!(parse_client_doc(&serde_json::json!({"redirect_uris": []})).is_err());
        assert!(parse_client_doc(
            &serde_json::json!({"redirect_uris": ["https://evil.example/cb", "custom://x"]})
        )
        .is_err());
    }

    fn refresh_fixture(client: &str, principal: &str) -> NewRefresh {
        NewRefresh {
            client_id: client.to_string(),
            principal_id: principal.to_string(),
            scopes: vec!["project:read".to_string()],
            resource: Resource::Instance,
            auth_time: 1_700_000_000,
        }
    }

    fn code_fixture(client: &str, principal: &str) -> NewCode {
        NewCode {
            client_id: client.to_string(),
            principal_id: principal.to_string(),
            redirect_uri: "https://app.noite.now/callback".to_string(),
            challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".to_string(),
            scopes: vec!["project:read".to_string()],
            resource: Resource::Instance,
            auth_time: 1_700_000_000,
        }
    }

    /// Codes are single-use and bound: a second redeem loses, a wrong
    /// client or verifier fails closed.
    #[tokio::test]
    async fn code_claim_is_single_use() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("principal");
        let mut conn = pool.acquire().await.expect("conn");
        let code = issue_code(&mut *conn, &code_fixture("c1", "p1"))
            .await
            .expect("issue");
        let view = claim_code(&mut conn, &code).await.expect("claim");
        assert_eq!(view.principal_id, "p1");
        assert_eq!(view.client_id, "c1");
        // Replay: consumed.
        assert_eq!(
            claim_code(&mut conn, &code).await,
            Err(ClaimError::Consumed)
        );
        // Unknown: unknown.
        assert_eq!(
            claim_code(&mut conn, "oc_bogus").await,
            Err(ClaimError::Unknown)
        );
    }

    /// Refresh rotation mints the next token; replaying a consumed one
    /// burns the family; a foreign client id fails without killing.
    #[tokio::test]
    async fn refresh_rotation_and_reuse_kill() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("principal");
        let mut conn = pool.acquire().await.expect("conn");
        let (family, first) = mint_refresh_family(&mut conn, &refresh_fixture("c1", "p1"))
            .await
            .expect("mint");
        let used = use_refresh(&mut conn, &first, "c1").await.expect("use");
        assert_eq!(used.family_id, family);
        // The successor carries the same grant (no narrowing here).
        let (_, next) = mint_refresh_in_family(&mut conn, &family, &refresh_fixture("c1", "p1"))
            .await
            .expect("rotate");
        assert_ne!(next, first);
        // The rotated-out token is now a reuse tripwire.
        assert_eq!(
            use_refresh(&mut conn, &first, "c1").await,
            Err(RefreshError::Reused)
        );
        // The family died with it: even the latest token refuses.
        assert_eq!(
            use_refresh(&mut conn, &next, "c1").await,
            Err(RefreshError::Revoked)
        );
        // A fresh family survives a wrong-client probe untouched.
        let (_, second) = mint_refresh_family(&mut conn, &refresh_fixture("c1", "p1"))
            .await
            .expect("mint");
        assert_eq!(
            use_refresh(&mut conn, &second, "other-client").await,
            Err(RefreshError::WrongClient)
        );
        use_refresh(&mut conn, &second, "c1")
            .await
            .expect("still live");
    }

    /// Rotation renews the 30-day expiry on the successor token, so a
    /// family used at least every 30 days never expires.
    #[tokio::test]
    async fn refresh_rotation_slides_expiry() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("principal");
        let mut conn = pool.acquire().await.expect("conn");
        let (family, first) = mint_refresh_family(&mut conn, &refresh_fixture("c1", "p1"))
            .await
            .expect("mint");
        let old_expires = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        sqlx::query("UPDATE oauth_refresh SET expires_at = ? WHERE token_digest = ?")
            .bind(&old_expires)
            .bind(crate::authority::bearer_digest(&first))
            .execute(&mut *conn)
            .await
            .expect("backdate");
        use_refresh(&mut conn, &first, "c1").await.expect("use");
        let (_, next) = mint_refresh_in_family(&mut conn, &family, &refresh_fixture("c1", "p1"))
            .await
            .expect("rotate");
        let next_expires: String =
            sqlx::query_scalar("SELECT expires_at FROM oauth_refresh WHERE token_digest = ?")
                .bind(crate::authority::bearer_digest(&next))
                .fetch_one(&mut *conn)
                .await
                .expect("expiry");
        let old: chrono::DateTime<chrono::Utc> = chrono::DateTime::parse_from_rfc3339(&old_expires)
            .expect("old")
            .with_timezone(&chrono::Utc);
        let new: chrono::DateTime<chrono::Utc> =
            chrono::DateTime::parse_from_rfc3339(&next_expires)
                .expect("new")
                .with_timezone(&chrono::Utc);
        assert!(new > old, "{next_expires} !> {old_expires}");
        let expected = chrono::Utc::now() + chrono::Duration::seconds(REFRESH_TTL_SECS);
        assert!((new - expected).num_seconds().abs() < 60, "{next_expires}");
    }

    /// Consent covers subsets on the same resource only.
    #[tokio::test]
    async fn consent_covers_subsets() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("principal");
        record_consent(
            &pool,
            "p1",
            "https://app.noite.now",
            &["project:read".to_string(), OFFLINE_SCOPE.to_string()],
            &Resource::Instance,
        )
        .await
        .expect("record");
        let view = find_consent(&pool, "p1", "https://app.noite.now")
            .await
            .expect("db")
            .expect("consent");
        assert!(consent_covers(
            &view,
            &["project:read".to_string()],
            &Resource::Instance,
            false
        ));
        assert!(consent_covers(
            &view,
            &["project:read".to_string()],
            &Resource::Instance,
            true
        ));
        assert!(!consent_covers(
            &view,
            &["project:deploy".to_string()],
            &Resource::Instance,
            false
        ));
        assert!(!consent_covers(
            &view,
            &["project:read".to_string()],
            &Resource::Project {
                project_id: "p".to_string()
            },
            false
        ));
        assert!(find_consent(&pool, "p1", "other")
            .await
            .expect("db")
            .is_none());
        // Without an offline approval marker, offline requests are not
        // covered even though the access scopes are.
        record_consent(
            &pool,
            "p1",
            "c1",
            &["project:read".to_string()],
            &Resource::Instance,
        )
        .await
        .expect("record");
        let view = find_consent(&pool, "p1", "c1")
            .await
            .expect("db")
            .expect("consent");
        assert!(consent_covers(
            &view,
            &["project:read".to_string()],
            &Resource::Instance,
            false
        ));
        assert!(!consent_covers(
            &view,
            &["project:read".to_string()],
            &Resource::Instance,
            true
        ));
    }
    /// PKCE shape gate: S256 only, challenge present and base64url-shaped.
    #[test]
    fn pkce_shape_gate() {
        let good = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(pkce_shapes_ok(good, Some("S256")));
        assert!(!pkce_shapes_ok(good, None));
        assert!(!pkce_shapes_ok(good, Some("plain")));
        assert!(!pkce_shapes_ok("", Some("S256")));
        assert!(!pkce_shapes_ok("has space in it", Some("S256")));
        assert!(pkce_verify(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            good
        ));
        assert!(!pkce_verify(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk!",
            good
        ));
    }

    /// Consent upsert narrows: re-consenting with less replaces the row.
    #[tokio::test]
    async fn consent_upsert_replaces() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("principal");
        record_consent(
            &pool,
            "p1",
            "c1",
            &["project:read".to_string(), "project:deploy".to_string()],
            &Resource::Instance,
        )
        .await
        .expect("record");
        record_consent(
            &pool,
            "p1",
            "c1",
            &["project:read".to_string()],
            &Resource::Instance,
        )
        .await
        .expect("narrow");
        let view = find_consent(&pool, "p1", "c1")
            .await
            .expect("db")
            .expect("consent");
        assert!(consent_covers(
            &view,
            &["project:read".to_string()],
            &Resource::Instance,
            false
        ));
        assert!(!consent_covers(
            &view,
            &["project:deploy".to_string()],
            &Resource::Instance,
            false
        ));
    }

    /// CIMD cache round-trips a validated document and honors negative
    /// entries without another fetch.
    #[tokio::test]
    async fn cimd_cache_roundtrip() {
        let (pool, _guard) = pool().await;
        let doc = serde_json::json!({
            "redirect_uris": ["https://client.example/cb"],
            "client_name": "Cached",
        });
        cimd_store(&pool, "https://client.example/", Some(&doc))
            .await
            .expect("store");
        let hit = cimd_cached(&pool, "https://client.example/")
            .await
            .expect("db")
            .expect("hit");
        let cached = hit.expect("positive");
        assert_eq!(
            cached.redirect_uris,
            vec!["https://client.example/cb".to_string()]
        );
        assert_eq!(cached.client_name, "Cached");
        // Negative entry: miss becomes a clean None, not an error.
        cimd_store(&pool, "https://gone.example/", None)
            .await
            .expect("store");
        let miss = cimd_cached(&pool, "https://gone.example/")
            .await
            .expect("db")
            .expect("entry");
        assert!(miss.is_none());
        // Unknown URL: outer None.
        assert!(cimd_cached(&pool, "https://fresh.example/")
            .await
            .expect("db")
            .is_none());
    }

    /// Client-id normalization: case, default port, and refuse-shapes
    /// collapse before the cache key.
    #[test]
    fn cimd_url_normalization() {
        assert_eq!(
            normalize_cimd_url("https://EXAMPLE.com:443/cb"),
            Some("https://example.com/cb".to_string())
        );
        assert_eq!(
            normalize_cimd_url("https://example.com/cb"),
            Some("https://example.com/cb".to_string())
        );
        for bad in [
            "http://example.com/cb",
            "https://user@example.com/cb",
            "https://example.com/cb#frag",
            "https://127.0.0.1/cb",
            "https://[::1]/cb",
            "not a url",
        ] {
            assert!(normalize_cimd_url(bad).is_none(), "{bad}");
        }
        // Non-default ports survive (they address a different server).
        assert_eq!(
            normalize_cimd_url("https://example.com:8443/cb"),
            Some("https://example.com:8443/cb".to_string())
        );
    }

    /// Digest revocation and refresh ownership: the revocation endpoint's
    /// two lookups.
    #[tokio::test]
    async fn digest_revocation_and_owner_lookup() {
        let (pool, _guard) = pool().await;
        create_principal(&pool, "p1", "operator", "p1")
            .await
            .expect("principal");
        let (_meta, bearer) = crate::authority::create_grant(
            &pool,
            &crate::authority::NewGrant {
                principal_id: "p1".to_string(),
                label: "t".to_string(),
                scopes: vec![crate::authority::Scope::ProjectRead],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        let mut conn = pool.acquire().await.expect("conn");
        let (id, owner) = crate::authority::revoke_grant_by_digest(
            &mut conn,
            &crate::authority::bearer_digest(&bearer),
        )
        .await
        .expect("db")
        .expect("revoked");
        assert_eq!(owner, "p1");
        assert!(!id.is_empty());
        // Second revoke: already dead, resolves to nothing (idempotent).
        assert!(crate::authority::revoke_grant_by_digest(
            &mut conn,
            &crate::authority::bearer_digest(&bearer)
        )
        .await
        .expect("db")
        .is_none());
        // Refresh owner: live token resolves, unknown digest does not.
        let (_family, token) = mint_refresh_family(&mut conn, &refresh_fixture("c1", "p1"))
            .await
            .expect("mint");
        let digest = crate::authority::bearer_digest(&token);
        let found = refresh_owner(&mut conn, &digest)
            .await
            .expect("db")
            .expect("owner");
        assert_eq!(found.1, "p1");
        assert!(refresh_owner(&mut conn, &digest[..32])
            .await
            .expect("db")
            .is_none());
    }
}
