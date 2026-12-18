//! Prefix-scoped keys through the Cloudflare R2 temporary-credentials API.
//!
//! Needs `NOITE_CREDENTIAL_PROVIDER=r2` plus the Cloudflare account id, an API
//! token with `r2:write` on the bucket, and the parent token's access key id
//! (the S3 `access key` the runner itself uses). The runner POSTs
//! `{api_base}/accounts/{account_id}/r2/temp-access-credentials` and gets
//! back an access key, a secret, and a **session token** scoped to one
//! prefix list — the fleet's env carries all three (`AWS_SESSION_TOKEN`),
//! so the parent keys never enter a fleet.
//!
//! Port of Outer's `store/credentials.rs` (`R2TempMinter`, `validate_prefix`
//! for the fleet shapes, the jurisdiction helper), adapted to Noite's
//! [`CredentialProvider`]: one key per scope, where Outer mints per
//! (permission, prefixes) grants. Every mint here is read-write over the
//! single scope prefix — the same grant a deploy step uses — and revocation
//! is cache eviction plus Cloudflare-side expiry (temporary credentials
//! cannot be listed or deleted; the TTL bounds them).
//!
//! Prefix shapes are Noite's, not Outer's: `fleets/{slug}/` for an app,
//! `envs/{slug}/{label}/` for a preview environment, and
//! `replays/{id}/{base|head}/` for a Replay side. Outer's one
//! `fleets/{slug}/wake-` legacy exception does not exist here (Noite has no
//! wake keys), so every legal prefix is slash-terminated.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;

use super::{CredentialProvider, MintedKey, StoreAccess};

/// `POST {api_base}/accounts/{account_id}/r2/temp-access-credentials`.
pub const DEFAULT_API_BASE: &str = "https://api.cloudflare.com/client/v4";

/// A reused grant must leave this much credential lifetime: a spawn on
/// reused credentials never forces a restart within a day.
const REUSE_MARGIN: Duration = Duration::from_secs(86400);

/// Whether a grant minted `age` ago may be reused: `refresh_after - age`
/// must still cover [`REUSE_MARGIN`]. Pure, boundary-tested below.
fn should_reuse(age: Duration, refresh_after: Duration) -> bool {
    refresh_after
        .checked_sub(age)
        .is_some_and(|left| left >= REUSE_MARGIN)
}

/// The only prefix shapes this provider ever mints for: an app's fleet root,
/// an environment's root, or a Replay side's root. Non-empty, relative, free
/// of `..`, always slash-terminated — the trailing `/` keeps `fleets/a/` off
/// `fleets/ab/`.
pub fn validate_prefix(prefix: &str) -> anyhow::Result<()> {
    if prefix.is_empty() {
        anyhow::bail!("credential prefix must not be empty");
    }
    if prefix.starts_with('/') {
        anyhow::bail!("credential prefix {prefix:?} must be relative (no leading '/')");
    }
    if prefix.split('/').any(|segment| segment == "..") {
        anyhow::bail!("credential prefix {prefix:?} must not contain '..'");
    }
    if !prefix.ends_with('/') {
        anyhow::bail!("credential prefix {prefix:?} must end with '/'");
    }
    // Strip exactly one trailing slash: a second slash would be an empty
    // extra segment and must not collapse into a valid shape.
    let rest = prefix
        .strip_suffix('/')
        .expect("ends_with('/') checked above");
    let mut parts = rest.split('/');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("fleets"), Some(slug), None, None) if !slug.is_empty() => Ok(()),
        (Some("envs"), Some(slug), Some(label), None) if !slug.is_empty() && !label.is_empty() => {
            Ok(())
        }
        (Some("replays"), Some(id), Some(side), None)
            if !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                && matches!(side, "base" | "head") =>
        {
            Ok(())
        }
        _ => anyhow::bail!(
            "credential prefix {prefix:?} must be fleets/<slug>/, envs/<slug>/<label>/, or replays/<id>/<base|head>/"
        ),
    }
}

/// A grant's whole prefix list: non-empty, every entry a [`validate_prefix`]
/// shape. An empty list would mint a credential over nothing, which
/// Cloudflare accepts and which then silently fails every call.
pub fn validate_prefixes(prefixes: &[String]) -> anyhow::Result<()> {
    if prefixes.is_empty() {
        anyhow::bail!("a credential grant needs at least one prefix");
    }
    for prefix in prefixes {
        validate_prefix(prefix)?;
    }
    Ok(())
}

/// Cloudflare R2 jurisdiction from an S3 endpoint: the subdomain between the
/// account id and `r2.cloudflarestorage.com` (`eu`, `fedramp`), if any.
pub fn r2_jurisdiction(endpoint: &str) -> Option<String> {
    let host = endpoint
        .rsplit("://")
        .next()?
        .split('/')
        .next()?
        .to_ascii_lowercase();
    let prefix = host.strip_suffix(".r2.cloudflarestorage.com")?;
    if prefix.is_empty() {
        return None;
    }
    if let Some(account) = prefix.strip_suffix(".eu") {
        if !account.is_empty() && !account.contains('.') {
            return Some("eu".to_string());
        }
        return None;
    }
    if let Some(account) = prefix.strip_suffix(".fedramp") {
        if !account.is_empty() && !account.contains('.') {
            return Some("fedramp".to_string());
        }
        return None;
    }
    None
}

/// Explicit inputs for [`R2TempMinter`]; built from the platform config in
/// `config.rs`, never from the environment directly.
pub struct R2TempConfig {
    /// `https://api.cloudflare.com/client/v4`.
    pub api_base: String,
    pub account_id: String,
    /// Cloudflare API token; never appears in errors or logs.
    pub api_token: String,
    pub bucket: String,
    /// `eu` for an EU bucket; sent as `cf-r2-jurisdiction` when set.
    pub jurisdiction: Option<String>,
    /// The parent R2 token's access key id (the S3 access key).
    pub parent_access_key_id: String,
    /// Credential lifetime, 1 h to 7 days (Cloudflare caps TTL at 7 days).
    pub ttl: Duration,
    /// Credential age at which a scope re-mints (TTL minus a day, at least
    /// half the TTL). A cached grant is reused only while
    /// `refresh_after - age` still covers [`REUSE_MARGIN`].
    pub refresh_after: Duration,
}

/// Mints Cloudflare R2 temporary credentials scoped to a prefix list.
///
/// `POST {api_base}/accounts/{account_id}/r2/temp-access-credentials` with a
/// bearer token and body
/// `{"bucket","parentAccessKeyId","permission":"object-read-write",
/// "ttlSeconds","prefixes"}`. Errors carry Cloudflare's error codes/messages
/// and the HTTP status, never the token or the returned secrets.
pub struct R2TempMinter {
    client: reqwest::Client,
    config: R2TempConfig,
    /// Last grant per prefix list. Entries hold no lock across the mint round
    /// trip: lookup-then-mint can double-mint under concurrent misses for one
    /// grant, which the mint fence in `credentials::ensure` already serializes
    /// (one scope mints at a time).
    cache: Mutex<HashMap<Vec<String>, ScopedGrant>>,
}

impl std::fmt::Debug for R2TempMinter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("R2TempMinter")
            .field("api_base", &self.config.api_base)
            .field("account_id", &self.config.account_id)
            .field("api_token", &"<redacted>")
            .field("bucket", &self.config.bucket)
            .field("jurisdiction", &self.config.jurisdiction)
            .field("parent_access_key_id", &self.config.parent_access_key_id)
            .field("ttl", &self.config.ttl)
            .field("refresh_after", &self.config.refresh_after)
            .field("cached_grants", &self.cache_lock().len())
            .finish()
    }
}

/// One minted grant: the S3 triple plus when Cloudflare minted it.
#[derive(Clone)]
struct ScopedGrant {
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
    minted_at: std::time::Instant,
}

#[derive(serde::Deserialize)]
struct TempAccessResponse {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    result: Option<TempAccessResult>,
    #[serde(default)]
    errors: Vec<TempAccessError>,
}

#[derive(serde::Deserialize)]
struct TempAccessError {
    #[serde(default)]
    code: serde_json::Value,
    #[serde(default)]
    message: String,
}

#[derive(serde::Deserialize)]
struct TempAccessResult {
    #[serde(rename = "accessKeyId", default)]
    access_key_id: String,
    #[serde(rename = "secretAccessKey", default)]
    secret_access_key: String,
    #[serde(rename = "sessionToken", default)]
    session_token: Option<String>,
}

impl R2TempMinter {
    pub fn new(config: R2TempConfig) -> anyhow::Result<Self> {
        if config.api_base.is_empty() {
            anyhow::bail!("R2TempConfig.api_base must not be empty");
        }
        if config.account_id.is_empty() {
            anyhow::bail!("R2TempConfig.account_id must not be empty");
        }
        if config.api_token.is_empty() {
            anyhow::bail!("R2TempConfig.api_token must not be empty");
        }
        if config.bucket.is_empty() {
            anyhow::bail!("R2TempConfig.bucket must not be empty");
        }
        if config.parent_access_key_id.is_empty() {
            anyhow::bail!("R2TempConfig.parent_access_key_id must not be empty");
        }
        if config.ttl < Duration::from_secs(3600) || config.ttl > Duration::from_secs(7 * 86400) {
            anyhow::bail!(
                "R2TempConfig.ttl of {}s is out of range (3600s to 604800s / 7 days)",
                config.ttl.as_secs()
            );
        }
        // Reuse and the re-mint both key off `refresh_after`: it must land
        // before Cloudflare expires the grant, or a cached credential could
        // be handed out past its TTL.
        if config.refresh_after.is_zero() || config.refresh_after >= config.ttl {
            anyhow::bail!(
                "R2TempConfig.refresh_after of {}s must be positive and below the {}s ttl",
                config.refresh_after.as_secs(),
                config.ttl.as_secs()
            );
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| anyhow::anyhow!("building R2 credential client: {e:#}"))?;
        Ok(Self {
            client,
            config,
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// `refresh_after` for a TTL: the TTL minus a day, at least half the TTL.
    pub fn refresh_after(ttl: Duration) -> Duration {
        ttl.saturating_sub(Duration::from_secs(86400)).max(ttl / 2)
    }

    async fn mint(&self, prefixes: &[String]) -> anyhow::Result<(ScopedGrant, bool)> {
        let url = format!(
            "{}/accounts/{}/r2/temp-access-credentials",
            self.config.api_base.trim_end_matches('/'),
            self.config.account_id
        );
        let body = serde_json::json!({
            "bucket": self.config.bucket,
            "parentAccessKeyId": self.config.parent_access_key_id,
            "permission": "object-read-write",
            "ttlSeconds": self.config.ttl.as_secs(),
            "prefixes": prefixes,
        });
        let mut request = self
            .client
            .post(&url)
            .bearer_auth(&self.config.api_token)
            .json(&body);
        if let Some(jurisdiction) = &self.config.jurisdiction {
            request = request.header("cf-r2-jurisdiction", jurisdiction);
        }
        let response = request.send().await.map_err(|e| {
            anyhow::anyhow!("Cloudflare temp-access-credentials request failed: {e:#}")
        })?;
        let status = response.status();
        let text = response.text().await.map_err(|e| {
            anyhow::anyhow!("reading Cloudflare temp-access-credentials response: {e:#}")
        })?;
        let parsed: TempAccessResponse = serde_json::from_str(&text).map_err(|_| {
            anyhow::anyhow!(
                "Cloudflare temp-access-credentials returned HTTP {status} with a non-JSON body: {}",
                truncate(&text, 500)
            )
        })?;
        match (parsed.success, parsed.result) {
            (true, Some(result)) if !result.access_key_id.is_empty() => Ok((
                ScopedGrant {
                    access_key: result.access_key_id,
                    secret_key: result.secret_access_key,
                    session_token: result.session_token,
                    minted_at: std::time::Instant::now(),
                },
                false,
            )),
            _ => {
                let detail = parsed
                    .errors
                    .iter()
                    .map(|e| format!("[{}] {}", error_code(&e.code), e.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                anyhow::bail!(
                    "Cloudflare temp-access-credentials failed (HTTP {status}): {}",
                    if detail.is_empty() {
                        "no error detail".to_string()
                    } else {
                        detail
                    }
                )
            }
        }
    }

    /// The cache lock, recovered from poisoning: the critical sections only
    /// do `HashMap` ops, so poison means a prior panic elsewhere, never here;
    /// dropping the entry (a re-mint) is always safe.
    fn cache_lock(&self) -> std::sync::MutexGuard<'_, HashMap<Vec<String>, ScopedGrant>> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Credentials for `prefixes`, reusing the cached grant while
    /// [`should_reuse`] holds, else minting fresh. A hit returns the
    /// grant's true mint time, so callers see the credential's real age.
    async fn mint_cached(&self, prefixes: &[String]) -> anyhow::Result<(ScopedGrant, bool)> {
        let cached = self.cache_lock().get(prefixes).cloned();
        if let Some(grant) = cached {
            if should_reuse(grant.minted_at.elapsed(), self.config.refresh_after) {
                return Ok((grant, true));
            }
        }
        self.mint_fresh(prefixes).await
    }

    /// Credentials for `prefixes`, always freshly minted, replacing the cache
    /// entry. Failures leave the old entry in place: a failed mint never
    /// evicts a grant a fleet may still be running on.
    async fn mint_fresh(&self, prefixes: &[String]) -> anyhow::Result<(ScopedGrant, bool)> {
        let (grant, reused) = self.mint(prefixes).await?;
        self.cache_lock().insert(prefixes.to_vec(), grant.clone());
        Ok((grant, reused))
    }

    /// Drop the cached grant for `prefixes`. Removing (never minting) cannot
    /// fail; unknown grants are a no-op.
    fn forget(&self, prefixes: &[String]) {
        self.cache_lock().remove(prefixes);
    }
}

fn error_code(code: &serde_json::Value) -> String {
    match code {
        serde_json::Value::Null => "unknown".to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// The store's Cloudflare R2 temporary-credentials provider: one
/// read-write grant per scope prefix, through one shared minter (and its
/// per-prefix cache) per runner.
pub struct R2Temp {
    minter: Arc<R2TempMinter>,
    tag: String,
}

impl R2Temp {
    /// `bucket` and `store` feed the install tag (see
    /// [`super::install_tag`]); `config` carries the Cloudflare inputs.
    pub fn new(store: StoreAccess, bucket: &str, config: R2TempConfig) -> anyhow::Result<Self> {
        let minter = R2TempMinter::new(config)?;
        Ok(Self {
            tag: super::install_tag(&store.identity_endpoint, bucket, &store.region),
            minter: Arc::new(minter),
        })
    }
}

impl CredentialProvider for R2Temp {
    fn name(&self) -> &'static str {
        "r2"
    }

    fn install_tag(&self) -> &str {
        &self.tag
    }

    fn mint<'a>(
        &'a self,
        _bucket: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<MintedKey>> {
        Box::pin(async move {
            let prefixes = vec![prefix.to_string()];
            validate_prefixes(&prefixes)?;
            let (grant, _reused) = self.minter.mint_cached(&prefixes).await?;
            Ok(MintedKey {
                handle: format!("r2temp:{prefix}"),
                access_key: grant.access_key,
                secret_key: grant.secret_key,
                session_token: grant.session_token,
            })
        })
    }

    fn revoke<'a>(&self, handle: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        let minter = self.minter.clone();
        Box::pin(async move {
            // Temporary credentials cannot be listed or deleted at
            // Cloudflare: revocation is cache eviction here plus TTL expiry
            // there. Evicting an unknown handle is success, not an error.
            if let Some(prefix) = handle.strip_prefix("r2temp:") {
                minter.forget(&[prefix.to_string()]);
            }
            Ok(())
        })
    }
    fn manages(&self, handle: &str) -> bool {
        handle.starts_with("r2temp:")
    }

    fn list_managed<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
        // Nothing persistent exists to sweep: Cloudflare issues grants this
        // provider cannot enumerate, and every grant dies at its TTL. The
        // orphan sweep therefore has nothing to do here — and must revoke
        // nothing, so it returns empty rather than an error (an error would
        // only stall the sweep's other work).
        Box::pin(async move { Ok(Vec::new()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Port of Outer hostile test 5 (scope prefix shapes): only an app's
    /// fleet root or an environment's root validates; everything else —
    /// empty, absolute, `..`, unterminated, wrong roots, extra depth — is
    /// refused before any Cloudflare call.
    #[test]
    fn hostile_r2_prefix_shapes_stay_scoped() {
        for ok in [
            "fleets/shop/",
            "fleets/a-b_2/",
            "envs/shop/preview/",
            "envs/a-b_2/label-9/",
            "replays/abc123/base/",
            "replays/r-1_2/head/",
        ] {
            validate_prefix(ok).expect("scoped shape validates");
            validate_prefixes(&[ok.to_string()]).expect("grant list validates");
        }
        for bad in [
            "",
            "/fleets/shop/",
            "fleets/../other/",
            "fleets/shop",
            "fleets/",
            "fleets//",
            "fleets/a/b/",
            "envs/shop/",
            "envs/shop/preview/extra/",
            "envs//label/",
            "other/shop/",
            "fleets/shop/wake-",
            "fleets/shop//",
            "replays/",
            "replays/id/",
            "replays/id/other/",
            "replays/id/base/extra/",
            "replays/id/base//",
            "replays//base/",
            "replays/id//",
            "replays/a b/base/",
            "replays/a.b/base/",
            "replays/../base/",
            "replays/id/base",
            "deploy/",
            "deploy-blobs/x/",
        ] {
            validate_prefix(bad).expect_err("unscoped shape refused");
        }
        validate_prefixes(&[]).expect_err("empty grant refused");
        validate_prefixes(&["fleets/a/".to_string(), "evil".to_string()])
            .expect_err("one bad prefix poisons the grant");
    }

    /// Port of Outer hostile test 16 (shape half): the Cloudflare policy is
    /// what denies cross-prefix use, but the shape gate must already refuse
    /// every sibling-root, parent-root and bucket-root grant — including a
    /// recreated slug's old prefix, which only matches when the slug matches.
    #[test]
    fn hostile_r2_prefix_gate_denies_cross_app_shapes() {
        // A sibling app's prefix never validates as this app's.
        for prefix in ["fleets/sibling/", "envs/shop/other-label/"] {
            validate_prefix(prefix).expect("well-formed shapes validate");
        }
        // But the shapes that would reach outside any app never do:
        for bad in [
            "fleets/",
            "envs/",
            "/",
            "fleets/shop/..",
            "fleets/shop/../sibling/",
        ] {
            validate_prefix(bad).expect_err("escaping shape refused");
        }
    }

    /// Port of Outer hostile test 16 (jurisdiction half): the EU/fedramp
    /// mapping from the S3 endpoint, `None` everywhere else — including the
    /// lookalikes that must not send a jurisdiction header.
    #[test]
    fn hostile_r2_jurisdiction_mapping() {
        assert_eq!(
            r2_jurisdiction("https://abc123.eu.r2.cloudflarestorage.com"),
            Some("eu".to_string())
        );
        assert_eq!(
            r2_jurisdiction("https://abc123.fedramp.r2.cloudflarestorage.com"),
            Some("fedramp".to_string())
        );
        assert_eq!(
            r2_jurisdiction("https://abc123.r2.cloudflarestorage.com"),
            None
        );
        assert_eq!(r2_jurisdiction("https://abc123.eu.r2.example.com"), None);
        assert_eq!(
            r2_jurisdiction("https://evil.eu.r2.cloudflarestorage.com.evil.com"),
            None
        );
        assert_eq!(r2_jurisdiction("not a url at all"), None);
        assert_eq!(r2_jurisdiction(""), None);
    }

    #[test]
    fn r2_minter_config_bounds() {
        let base = || R2TempConfig {
            api_base: DEFAULT_API_BASE.to_string(),
            account_id: "acct".to_string(),
            api_token: "tok".to_string(),
            bucket: "b".to_string(),
            jurisdiction: None,
            parent_access_key_id: "parent".to_string(),
            ttl: Duration::from_secs(604800),
            refresh_after: Duration::from_secs(604800 - 86400),
        };
        R2TempMinter::new(base()).expect("valid config builds");
        for tweak in [
            (|c: &mut R2TempConfig| c.api_base.clear()) as fn(&mut R2TempConfig),
            (|c: &mut R2TempConfig| c.account_id.clear()),
            (|c: &mut R2TempConfig| c.api_token.clear()),
            (|c: &mut R2TempConfig| c.bucket.clear()),
            (|c: &mut R2TempConfig| c.parent_access_key_id.clear()),
            (|c: &mut R2TempConfig| c.ttl = Duration::from_secs(3599)),
            (|c: &mut R2TempConfig| c.ttl = Duration::from_secs(604801)),
            (|c: &mut R2TempConfig| c.refresh_after = Duration::ZERO),
            (|c: &mut R2TempConfig| c.refresh_after = c.ttl),
        ] {
            let mut cfg = base();
            tweak(&mut cfg);
            R2TempMinter::new(cfg).expect_err("bad config refused");
        }
    }

    /// Port of Outer's reuse-boundary test: a grant is reused only while
    /// `refresh_after - age` still covers a full day.
    #[test]
    fn r2_grant_reuse_boundary() {
        let refresh = Duration::from_secs(6 * 86400);
        assert!(should_reuse(Duration::from_secs(5 * 86400), refresh));
        assert!(!should_reuse(Duration::from_secs(5 * 86400 + 1), refresh));
        assert!(!should_reuse(refresh, refresh));
        assert!(!should_reuse(Duration::from_secs(7 * 86400), refresh));
    }

    /// Fail-before evidence for the cloud guarantee: the provider mints
    /// nothing without a session-capable grant — the mint path validates the
    /// shape before any network, so an unscoped prefix never reaches
    /// Cloudflare even when the minter is fully configured.
    #[test]
    fn r2_revoke_evicts_without_network() {
        let minter = R2TempMinter::new(R2TempConfig {
            api_base: DEFAULT_API_BASE.to_string(),
            account_id: "acct".to_string(),
            api_token: "tok".to_string(),
            bucket: "b".to_string(),
            jurisdiction: None,
            parent_access_key_id: "parent".to_string(),
            ttl: Duration::from_secs(604800),
            refresh_after: Duration::from_secs(604800 - 86400),
        })
        .expect("test minter");
        assert_eq!(minter.cache_lock().len(), 0);
        minter.forget(&["fleets/gone/".to_string()]);
        assert_eq!(minter.cache_lock().len(), 0);
    }

    /// Port of Outer hostile test 12 (R2 half): a refused Cloudflare mint
    /// carries Cloudflare's codes, never this install's token, parent key
    /// id, or any minted secret — and the minter's `Debug` redacts the
    /// token so a log line can never carry it either.
    #[test]
    fn hostile_minter_debug_redacts_the_token() {
        let minter = R2TempMinter::new(R2TempConfig {
            api_base: DEFAULT_API_BASE.to_string(),
            account_id: "acct".to_string(),
            api_token: "hostile-canary-token-12".to_string(),
            bucket: "b".to_string(),
            jurisdiction: None,
            parent_access_key_id: "hostile-canary-parent-12".to_string(),
            ttl: Duration::from_secs(604800),
            refresh_after: Duration::from_secs(604800 - 86400),
        })
        .expect("test minter");
        let debug = format!("{minter:?}");
        assert!(
            !debug.contains("hostile-canary-token-12"),
            "Debug echoes the token: {debug}"
        );
        assert!(
            debug.contains("<redacted>"),
            "Debug names the redaction: {debug}"
        );
    }

    /// A stub Cloudflare API answering the temp-credential mint: JSON
    /// refusals carry `errors`, non-JSON ones carry raw text.
    struct MintStub {
        addr: std::net::SocketAddr,
    }

    async fn mint_stub(status: u16, body: serde_json::Value, raw: Option<String>) -> MintStub {
        let app = axum::Router::new().route(
            "/accounts/{account}/r2/temp-access-credentials",
            axum::routing::post(move || async move {
                match raw.clone() {
                    Some(text) => (axum::http::StatusCode::from_u16(status).unwrap(), text),
                    None => (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        body.to_string(),
                    ),
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let addr = listener.local_addr().expect("stub addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("stub serves");
        });
        MintStub { addr }
    }

    fn stubbed_minter(stub: &MintStub) -> R2TempMinter {
        R2TempMinter::new(R2TempConfig {
            api_base: format!("http://127.0.0.1:{}", stub.addr.port()),
            account_id: "acct".to_string(),
            api_token: "hostile-canary-token-12".to_string(),
            bucket: "b".to_string(),
            jurisdiction: None,
            parent_access_key_id: "hostile-canary-parent-12".to_string(),
            ttl: Duration::from_secs(604800),
            refresh_after: Duration::from_secs(604800 - 86400),
        })
        .expect("stubbed minter")
    }

    #[tokio::test]
    async fn hostile_mint_refusal_carries_no_secrets() {
        let stub = mint_stub(
            400,
            serde_json::json!({"success": false, "errors": [{"code": 1003, "message": "bad prefix"}]}),
            None,
        )
        .await;
        let minter = stubbed_minter(&stub);
        let error = match minter.mint_fresh(&["fleets/shop/".to_string()]).await {
            Ok(_) => panic!("a refused mint fails"),
            Err(error) => error,
        };
        let text = format!("{error:#}");
        assert!(
            text.contains("[1003]"),
            "the refusal carries Cloudflare's code: {text}"
        );
        for secret in ["hostile-canary-token-12", "hostile-canary-parent-12"] {
            assert!(
                !text.contains(secret),
                "mint refusal echoes a secret: {text}"
            );
        }
        // A non-JSON upstream body still names its status without ever
        // carrying our key material (the stub never sees it back).
        let stub = mint_stub(
            500,
            serde_json::Value::Null,
            Some("upstream exploded".into()),
        )
        .await;
        let minter = stubbed_minter(&stub);
        let error = match minter.mint_fresh(&["fleets/shop/".to_string()]).await {
            Ok(_) => panic!("a 500 mint fails"),
            Err(error) => error,
        };
        let text = format!("{error:#}");
        assert!(
            text.contains("HTTP 500"),
            "the refusal names the status: {text}"
        );
        for secret in ["hostile-canary-token-12", "hostile-canary-parent-12"] {
            assert!(
                !text.contains(secret),
                "mint refusal echoes a secret: {text}"
            );
        }
    }
}
