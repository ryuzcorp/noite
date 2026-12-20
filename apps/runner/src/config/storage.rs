//! Transfer destinations, scratch grants, import limits, R2 temp credentials.
use std::env;

use super::common::*;
use super::Config;
use crate::host::credentials::{
    r2_jurisdiction, ProviderSetting, R2TempConfig, R2TempMinter, R2_DEFAULT_API_BASE,
};

/// The bundled RustFS store's dev credentials (`docker/compose.yaml`,
/// `.env.example`). `validate` refuses them on a non-localhost domain.
pub(crate) const DEV_S3_ACCESS_KEY: &str = "noiteaccess";
pub(crate) const DEV_S3_SECRET_KEY: &str = "noitesecretnoitesecretnoite12";
/// Canonical origin of the operator transfer destination endpoint.
///
/// The endpoint is an identity, not a base path: S3 keys already carry the
/// bucket and the operator prefix, so a non-root path (or a query,
/// fragment or userinfo) would make the request spelling and the stored
/// identity disagree. Scheme/host case and a trailing slash are cosmetic and
/// normalize away. The returned string is the only endpoint used for I/O,
/// destination locks, receipts and the idempotency hash.
pub(crate) fn canonical_transfer_endpoint(raw: &str) -> Result<String, &'static str> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| "is not a URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("must be http(s)");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "must not carry userinfo; use NOITE_TRANSFER_DEST_ACCESS_KEY_ID/SECRET_ACCESS_KEY",
        );
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err("must be an origin (no path, query or fragment)");
    }
    let host = url.host_str().ok_or("must name a host")?;
    let mut endpoint = format!("{}://{}", url.scheme(), host.to_ascii_lowercase());
    if let Some(port) = url.port() {
        endpoint.push(':');
        endpoint.push_str(&port.to_string());
    }
    Ok(endpoint)
}

/// Operator transfer destination (`NOITE_TRANSFER_DEST_*`, stack spec §7):
/// `Some` only when endpoint and both key halves are set, with the endpoint
/// canonicalized to an origin. Blank disables export; a partial set refuses
/// the boot rather than half-configuring a write path with credentials.
pub(crate) fn parse_transfer_destination(
    problems: &mut Vec<String>,
) -> Option<TransferDestination> {
    let present = |key: &str| env::var(key).ok().filter(|v| !v.trim().is_empty());
    let endpoint = present("NOITE_TRANSFER_DEST_ENDPOINT");
    let access_key_id = present("NOITE_TRANSFER_DEST_ACCESS_KEY_ID");
    let secret_access_key = present("NOITE_TRANSFER_DEST_SECRET_ACCESS_KEY");
    let session_token = present("NOITE_TRANSFER_DEST_SESSION_TOKEN");
    match (&endpoint, &access_key_id, &secret_access_key) {
        (None, None, None) => {
            if session_token.is_some() {
                problems.push(
                    "NOITE_TRANSFER_DEST_SESSION_TOKEN is set but \
                     NOITE_TRANSFER_DEST_ENDPOINT/ACCESS_KEY_ID/SECRET_ACCESS_KEY are not"
                        .into(),
                );
            }
            None
        }
        (Some(endpoint), Some(access_key_id), Some(secret_access_key)) => {
            let endpoint = match canonical_transfer_endpoint(endpoint) {
                Ok(endpoint) => endpoint,
                Err(detail) => {
                    problems.push(format!("NOITE_TRANSFER_DEST_ENDPOINT {detail}"));
                    return None;
                }
            };
            let region = present("NOITE_TRANSFER_DEST_REGION")
                .or_else(|| env::var("AWS_REGION").ok().filter(|v| !v.trim().is_empty()))
                .unwrap_or_else(|| "us-east-1".into());
            Some(TransferDestination {
                endpoint,
                access_key_id: access_key_id.clone(),
                secret_access_key: secret_access_key.clone(),
                session_token,
                region,
            })
        }
        _ => {
            problems.push(
                "NOITE_TRANSFER_DEST_ENDPOINT, NOITE_TRANSFER_DEST_ACCESS_KEY_ID and \
                 NOITE_TRANSFER_DEST_SECRET_ACCESS_KEY must all be set or all be empty"
                    .into(),
            );
            None
        }
    }
}

/// Dedicated D1 verification scratch store (`NOITE_TRANSFER_SCRATCH_*`).
/// Endpoint, bucket, prefix and both key halves must be set together; a
/// partial set refuses the boot. The credential must not be the runner's
/// fleet root key, and the store must be a dedicated bucket when it shares
/// the fleet endpoint (the verifier deletes its own prefix and must never
/// share the fleet bucket).
pub(crate) fn parse_transfer_scratch(problems: &mut Vec<String>) -> Option<TransferScratch> {
    let present = |key: &str| env::var(key).ok().filter(|v| !v.trim().is_empty());
    let endpoint = present("NOITE_TRANSFER_SCRATCH_ENDPOINT");
    let bucket = present("NOITE_TRANSFER_SCRATCH_BUCKET");
    let prefix = present("NOITE_TRANSFER_SCRATCH_PREFIX");
    let any = endpoint.is_some() || bucket.is_some() || prefix.is_some();
    if !any {
        return None;
    }
    let (Some(endpoint), Some(bucket), Some(prefix)) = (endpoint, bucket, prefix) else {
        problems.push(
            "NOITE_TRANSFER_SCRATCH_ENDPOINT, _BUCKET and _PREFIX must all be set or all be empty"
                .into(),
        );
        return None;
    };
    let endpoint = match canonical_transfer_endpoint(&endpoint) {
        Ok(endpoint) => endpoint,
        Err(detail) => {
            problems.push(format!("NOITE_TRANSFER_SCRATCH_ENDPOINT {detail}"));
            return None;
        }
    };
    let bucket = bucket.trim().to_string();
    if bucket.is_empty()
        || bucket.len() > 255
        || bucket.contains('/')
        || bucket.chars().any(char::is_control)
    {
        problems.push(
            "NOITE_TRANSFER_SCRATCH_BUCKET must be a bounded bucket name (no `/` or controls)"
                .into(),
        );
        return None;
    }
    let prefix = prefix.trim().trim_end_matches('/').to_string();
    let prefix_ok = !prefix.is_empty()
        && prefix.len() <= 512
        && !prefix.starts_with('/')
        && !prefix.contains("//")
        && !prefix
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\' || c == '?' || c == '#')
        && prefix
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
    if !prefix_ok {
        problems
            .push("NOITE_TRANSFER_SCRATCH_PREFIX must be a non-empty, path-safe key prefix".into());
        return None;
    }
    let region = present("NOITE_TRANSFER_SCRATCH_REGION")
        .or_else(|| env::var("AWS_REGION").ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "us-east-1".into());
    Some(TransferScratch {
        endpoint,
        bucket,
        prefix,
        region,
    })
}

/// Parse one `NOITE_TRANSFER_SOURCE_HOSTS` entry (`host` or `host:port`).
/// A URL, userinfo, path, query or fragment is refused: this list names a
/// destination, not a request spelling.
pub(crate) fn parse_transfer_source_host(raw: &str) -> Result<TransferSourceHost, &'static str> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("is empty");
    }
    if raw.contains("://") {
        return Err("must be `host[:port]`, not a URL");
    }
    let url = reqwest::Url::parse(&format!("http://{raw}")).map_err(|_| "is not `host[:port]`")?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("must be `host[:port]` with no userinfo, path, query or fragment");
    }
    let host = url.host_str().ok_or("names no host")?;
    Ok(TransferSourceHost {
        host: host.to_ascii_lowercase(),
        port: url.port(),
    })
}

/// Extra allowlisted import source hosts (`NOITE_TRANSFER_SOURCE_HOSTS`,
/// comma/whitespace separated). A malformed entry is a boot problem: an
/// allowlist the operator mis-typed must not silently mean something else.
pub(crate) fn parse_transfer_source_hosts(problems: &mut Vec<String>) -> Vec<TransferSourceHost> {
    let Ok(raw) = env::var("NOITE_TRANSFER_SOURCE_HOSTS") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in raw
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter(|entry| !entry.is_empty())
    {
        match parse_transfer_source_host(entry) {
            Ok(host) => {
                if !out.contains(&host) {
                    out.push(host);
                }
            }
            Err(detail) => problems.push(format!(
                "NOITE_TRANSFER_SOURCE_HOSTS entry {entry:?} {detail}"
            )),
        }
    }
    out
}

pub(crate) fn parse_transfer_import_limits(problems: &mut Vec<String>) -> TransferImportLimits {
    TransferImportLimits {
        max_objects: env_u64_bounded(
            "NOITE_TRANSFER_IMPORT_MAX_OBJECTS",
            TRANSFER_IMPORT_MAX_OBJECTS_DEFAULT,
            TRANSFER_IMPORT_MAX_OBJECTS_CEILING,
            "the artifact verifier's object ceiling",
            problems,
        ),
        max_bytes: env_u64_bounded(
            "NOITE_TRANSFER_IMPORT_MAX_BYTES",
            TRANSFER_IMPORT_MAX_BYTES_DEFAULT,
            TRANSFER_IMPORT_MAX_BYTES_CEILING,
            "the artifact verifier's byte ceiling",
            problems,
        ),
        deadline_secs: env_u64_bounded(
            "NOITE_TRANSFER_IMPORT_DEADLINE_SECS",
            TRANSFER_IMPORT_DEADLINE_SECS_DEFAULT,
            TRANSFER_IMPORT_DEADLINE_SECS_MAX,
            "the stale-claim lease (3300 s)",
            problems,
        ),
    }
}

/// Origin host and effective port of an http(s) endpoint, lowercased. Used by
/// the import allowlist and its DNS pinning.
pub(crate) fn endpoint_host_port(endpoint: &str) -> Option<(String, u16)> {
    let url = reqwest::Url::parse(endpoint.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    Some((
        url.host_str()?.to_ascii_lowercase(),
        url.port_or_known_default()?,
    ))
}

/// Whether an import may dial `host:port`. The runner's own configured store
/// endpoints are always allowed (prod's source is its rustfs); the operator
/// allowlist adds more. A bare `host` entry allows any port.
pub(crate) fn transfer_source_host_allowed(config: &Config, host: &str, port: u16) -> bool {
    let host = host.to_ascii_lowercase();
    let entry_matches = |entry: &TransferSourceHost| {
        entry.host.eq_ignore_ascii_case(&host) && entry.port.is_none_or(|allowed| allowed == port)
    };
    if config.transfer_source_hosts.iter().any(entry_matches) {
        return true;
    }
    let mut configured: Vec<&str> = vec![
        config.s3_endpoint.as_str(),
        config.s3_endpoint_as_configured.as_str(),
        config.s3_public_endpoint.as_str(),
    ];
    if let Some(destination) = &config.transfer_destination {
        configured.push(destination.endpoint.as_str());
    }
    configured
        .into_iter()
        .any(|endpoint| endpoint_host_port(endpoint).is_some_and(|(h, p)| h == host && p == port))
}

/// Whether `host:port` is one of the runner's own configured store
/// endpoints. Those may resolve to loopback/private/link-local addresses
/// (the bundled rustfs does); an allowlisted hostname elsewhere may not
/// resolve to loopback/link-local/metadata unless it is an IP literal.
pub(crate) fn transfer_source_is_configured(config: &Config, host: &str, port: u16) -> bool {
    let host = host.to_ascii_lowercase();
    let mut configured: Vec<&str> = vec![
        config.s3_endpoint.as_str(),
        config.s3_endpoint_as_configured.as_str(),
        config.s3_public_endpoint.as_str(),
    ];
    if let Some(destination) = &config.transfer_destination {
        configured.push(destination.endpoint.as_str());
    }
    configured
        .into_iter()
        .any(|endpoint| endpoint_host_port(endpoint).is_some_and(|(h, p)| h == host && p == port))
}

/// Cloudflare R2 temporary-credentials inputs (`NOITE_R2_*`): `Some` only
/// when the account id and API token are both set (the parent key defaults
/// to the runner's own S3 access key). One-sided configuration is a boot
/// problem, not a silent half: a fleet must never run on a grant minted by
/// a key the operator did not mean. Mirrors Outer's `OUTER_R2_*` bounds
/// (TTL 3600..=604800, refresh at TTL minus a day, at least half the TTL).
pub(crate) fn parse_r2_temp_config(
    setting: ProviderSetting,
    s3_endpoint: &str,
    s3_bucket: &str,
    problems: &mut Vec<String>,
) -> Option<R2TempConfig> {
    let present = |key: &str| env::var(key).ok().filter(|v| !v.trim().is_empty());
    let account_id = present("NOITE_R2_ACCOUNT_ID");
    let api_token = present("NOITE_R2_API_TOKEN");
    match (setting, account_id, api_token) {
        (ProviderSetting::R2, None, _) | (ProviderSetting::R2, _, None) => {
            problems.push(
                "NOITE_CREDENTIAL_PROVIDER=r2 needs NOITE_R2_ACCOUNT_ID and \
                NOITE_R2_API_TOKEN both set (got one of two)"
                    .to_string(),
            );
            None
        }
        (_, None, None) => None,
        (_, None, _) | (_, _, None) => {
            problems.push(
                "NOITE_R2_ACCOUNT_ID and NOITE_R2_API_TOKEN must both be set or \
                both be empty (got one of two)"
                    .to_string(),
            );
            None
        }
        (_, Some(account_id), Some(api_token)) => {
            let ttl_secs: u64 = env_num("NOITE_R2_CREDENTIAL_TTL_S", 604_800, "seconds", problems);
            if !(3600..=604_800).contains(&ttl_secs) {
                problems.push(format!(
                    "NOITE_R2_CREDENTIAL_TTL_S={ttl_secs} must be between 3600 and 604800 \
                    (Cloudflare caps temporary-credential TTL at 7 days)"
                ));
            }
            let ttl = std::time::Duration::from_secs(ttl_secs.clamp(3600, 604_800));
            Some(R2TempConfig {
                api_base: env_or(&["NOITE_R2_API_BASE"], R2_DEFAULT_API_BASE),
                account_id,
                api_token,
                bucket: s3_bucket.to_string(),
                jurisdiction: r2_jurisdiction(s3_endpoint),
                parent_access_key_id: present("NOITE_R2_PARENT_ACCESS_KEY_ID").unwrap_or_else(
                    || {
                        env::var("AWS_ACCESS_KEY_ID")
                            .or_else(|_| env::var("RUSTFS_ACCESS_KEY"))
                            .unwrap_or_else(|_| DEV_S3_ACCESS_KEY.into())
                    },
                ),
                ttl,
                refresh_after: R2TempMinter::refresh_after(ttl),
            })
        }
    }
}
/// Out-of-band credentials for the operator transfer destination (stack
/// spec §7). The destination endpoint, bucket, and prefix travel in the
/// request, but the endpoint is bound to this configured origin: a caller
/// can never point the runner's store credentials at a host the operator
/// did not configure. Keys never appear in the request, the manifest, the
/// audit trail, or a `Debug` rendering.
#[derive(Clone)]
pub struct TransferDestination {
    /// Normalized endpoint origin (no userinfo, no trailing slash).
    pub endpoint: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub region: String,
}

impl std::fmt::Debug for TransferDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferDestination")
            .field("endpoint", &self.endpoint)
            .field("access_key_id", &"[redacted]")
            .field("secret_access_key", &"[redacted]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[redacted]"),
            )
            .field("region", &self.region)
            .finish()
    }
}

/// Dedicated object-store grant for detached D1 verification during an
/// operator import (`NOITE_TRANSFER_SCRATCH_*`). Kept wholly out of the
/// import request and manifest: the operator names the bucket, base prefix
/// and a prefix-scoped credential, and the runner proves the bucket has no
/// version history before writing anything. `None` means an import of a
/// materialized D1 database refuses; a declared-but-never-materialized
/// database needs no scratch store at all.
#[derive(Clone)]
pub struct TransferScratch {
    /// Normalized endpoint origin (no userinfo, no trailing slash). Must be
    /// the configured scoped provider's endpoint; the runner's control keys
    /// sign the versioning probe and mint the child key there.
    pub endpoint: String,
    pub bucket: String,
    /// Base prefix the verifier appends `d1-verify/<operation-id>` to.
    pub prefix: String,
    pub region: String,
}

impl std::fmt::Debug for TransferScratch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferScratch")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("region", &self.region)
            .finish()
    }
}

/// One operator-supplied import source host (`NOITE_TRANSFER_SOURCE_HOSTS`):
/// a bare `host` (any port) or `host:port`. The runner's own configured store
/// endpoints are always allowed; this list adds more, e.g. the source
/// runner's artifact store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferSourceHost {
    pub host: String,
    /// `None` allows any port for this host.
    pub port: Option<u16>,
}

/// Bounds for one operator transfer import. The defaults are conservative
/// (one project move, not an unbounded mirror): 100k objects, 100 GiB and
/// 30 minutes. The deadline is capped below the one-hour stale-claim lease so
/// a live import is never reclaimed by a retry.
#[derive(Clone, Copy, Debug)]
pub struct TransferImportLimits {
    pub max_objects: u64,
    pub max_bytes: u64,
    pub deadline_secs: u64,
}

impl Default for TransferImportLimits {
    fn default() -> Self {
        Self {
            max_objects: TRANSFER_IMPORT_MAX_OBJECTS_DEFAULT,
            max_bytes: TRANSFER_IMPORT_MAX_BYTES_DEFAULT,
            deadline_secs: TRANSFER_IMPORT_DEADLINE_SECS_DEFAULT,
        }
    }
}

pub const TRANSFER_IMPORT_MAX_OBJECTS_DEFAULT: u64 = 100_000;
pub const TRANSFER_IMPORT_MAX_BYTES_DEFAULT: u64 = 100 * 1024 * 1024 * 1024;
pub const TRANSFER_IMPORT_DEADLINE_SECS_DEFAULT: u64 = 1_800;
/// Hard ceiling for the configured deadline: the stale-claim lease is one
/// hour, so a longer deadline could be reclaimed while still running.
pub const TRANSFER_IMPORT_DEADLINE_SECS_MAX: u64 = 3_300;
/// Mirrors the artifact verifier's hard inventory ceilings; a configured
/// value above these would make every import refuse.
const TRANSFER_IMPORT_MAX_OBJECTS_CEILING: u64 = 1_000_000;
const TRANSFER_IMPORT_MAX_BYTES_CEILING: u64 = 100 * 1024 * 1024 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::super::common::with_env;
    use super::*;
    use crate::config::{config_for_tests, Config};
    use crate::host::credentials::Credentials;
    #[test]
    fn transfer_destination_is_blank_or_a_complete_origin() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("blank transfer destination boots");
            assert!(cfg.transfer_destination.is_none());
        });
        with_env(
            &[
                (
                    "NOITE_TRANSFER_DEST_ENDPOINT",
                    "HTTPS://S3.Example.COM:443/",
                ),
                ("NOITE_TRANSFER_DEST_ACCESS_KEY_ID", "id"),
                ("NOITE_TRANSFER_DEST_SECRET_ACCESS_KEY", "secret"),
                ("NOITE_TRANSFER_DEST_REGION", "eu-west-1"),
            ],
            || {
                let cfg = Config::from_env().expect("complete destination boots");
                let destination = cfg.transfer_destination.expect("configured");
                assert_eq!(destination.endpoint, "https://s3.example.com");
                assert_eq!(destination.region, "eu-west-1");
            },
        );

        with_env(
            &[("NOITE_TRANSFER_DEST_ENDPOINT", "https://s3.example.com")],
            || {
                let error = Config::from_env().expect_err("a partial set fails closed");
                assert!(
                    format!("{error:#}").contains("must all be set"),
                    "{error:#}"
                );
            },
        );
        with_env(&[("NOITE_TRANSFER_DEST_SESSION_TOKEN", "token")], || {
            let error = Config::from_env().expect_err("a lone token fails closed");
            assert!(
                format!("{error:#}").contains("NOITE_TRANSFER_DEST_SESSION_TOKEN"),
                "{error:#}"
            );
        });

        for endpoint in [
            "https://s3.example.com/bucket",
            "https://s3.example.com?query=1",
            "https://s3.example.com#fragment",
            "https://user:pass@s3.example.com",
            "ftp://s3.example.com",
        ] {
            with_env(
                &[
                    ("NOITE_TRANSFER_DEST_ENDPOINT", endpoint),
                    ("NOITE_TRANSFER_DEST_ACCESS_KEY_ID", "id"),
                    ("NOITE_TRANSFER_DEST_SECRET_ACCESS_KEY", "secret"),
                ],
                || {
                    let error = Config::from_env().expect_err("not an endpoint origin");
                    assert!(
                        format!("{error:#}").contains("NOITE_TRANSFER_DEST_ENDPOINT"),
                        "names the var for {endpoint:?}: {error:#}"
                    );
                },
            );
        }
    }

    #[test]
    fn transfer_scratch_is_blank_or_a_complete_dedicated_grant() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("blank scratch boots");
            assert!(cfg.transfer_scratch.is_none());
        });
        with_env(
            &[
                ("NOITE_TRANSFER_SCRATCH_ENDPOINT", "HTTP://RUSTFS:9000/"),
                ("NOITE_TRANSFER_SCRATCH_BUCKET", "scratch"),
                ("NOITE_TRANSFER_SCRATCH_PREFIX", "d1/"),
                ("NOITE_TRANSFER_SCRATCH_REGION", "eu-west-1"),
            ],
            || {
                let cfg = Config::from_env().expect("complete scratch boots");
                let scratch = cfg.transfer_scratch.expect("configured");
                assert_eq!(scratch.endpoint, "http://rustfs:9000");
                assert_eq!(scratch.bucket, "scratch");
                assert_eq!(scratch.prefix, "d1");
                assert_eq!(scratch.region, "eu-west-1");
            },
        );
        with_env(
            &[("NOITE_TRANSFER_SCRATCH_ENDPOINT", "https://s3.example.com")],
            || {
                let error = Config::from_env().expect_err("a partial set fails closed");
                assert!(
                    format!("{error:#}").contains("NOITE_TRANSFER_SCRATCH_ENDPOINT"),
                    "{error:#}"
                );
            },
        );
        for prefix in ["/absolute", "a//b", "a/../b", "a b", "d1\\"] {
            with_env(
                &[
                    ("NOITE_TRANSFER_SCRATCH_ENDPOINT", "https://s3.example.com"),
                    ("NOITE_TRANSFER_SCRATCH_BUCKET", "scratch"),
                    ("NOITE_TRANSFER_SCRATCH_PREFIX", prefix),
                ],
                || {
                    let error = Config::from_env().expect_err("not a path-safe prefix");
                    assert!(
                        format!("{error:#}").contains("NOITE_TRANSFER_SCRATCH_PREFIX"),
                        "{prefix:?}: {error:#}"
                    );
                },
            );
        }
        // The runner's fleet bucket and root-key topology are refused: a
        // one-operation child key must be minted by a scoped provider.
        let mut cfg = config_for_tests();
        cfg.transfer_scratch = Some(TransferScratch {
            endpoint: cfg.s3_endpoint.clone(),
            bucket: cfg.s3_bucket.clone(),
            prefix: "d1".into(),
            region: "us-east-1".into(),
        });
        cfg.credentials = Credentials::Root {
            reason: "test".into(),
        };
        let error = cfg
            .validate()
            .expect_err("root keys and the fleet bucket are refused");
        let message = format!("{error:#}");
        assert!(
            message.contains("dedicated bucket") && message.contains("scoped credential provider"),
            "{message}"
        );

        let mut cfg = config_for_tests();
        cfg.transfer_scratch = Some(TransferScratch {
            endpoint: "https://elsewhere.example".into(),
            bucket: "scratch".into(),
            prefix: "d1".into(),
            region: "us-east-1".into(),
        });
        let error = cfg
            .validate()
            .expect_err("a different store endpoint is refused");
        assert!(
            format!("{error:#}").contains("provider's endpoint"),
            "{error:#}"
        );
    }

    #[test]
    fn transfer_source_hosts_parse_and_default_to_configured_endpoints() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("defaults boot");
            assert!(cfg.transfer_source_hosts.is_empty());
            assert!(transfer_source_host_allowed(&cfg, "rustfs", 9000));
            assert!(!transfer_source_host_allowed(&cfg, "evil.example", 80));
        });
        with_env(
            &[(
                "NOITE_TRANSFER_SOURCE_HOSTS",
                "Artifact.Example:9443, host-second, [::1]:9000",
            )],
            || {
                let cfg = Config::from_env().expect("allowlist boots");
                assert_eq!(
                    cfg.transfer_source_hosts,
                    vec![
                        TransferSourceHost {
                            host: "artifact.example".into(),
                            port: Some(9443),
                        },
                        TransferSourceHost {
                            host: "host-second".into(),
                            port: None,
                        },
                        TransferSourceHost {
                            host: "[::1]".into(),
                            port: Some(9000),
                        },
                    ]
                );
                assert!(transfer_source_host_allowed(&cfg, "artifact.example", 9443));
                assert!(!transfer_source_host_allowed(
                    &cfg,
                    "artifact.example",
                    9000
                ));
                // A bare host allows any port.
                assert!(transfer_source_host_allowed(&cfg, "host-second", 8090));
            },
        );
        with_env(
            &[("NOITE_TRANSFER_SOURCE_HOSTS", "https://evil.example")],
            || {
                let error = Config::from_env().expect_err("a URL is not a host");
                assert!(
                    format!("{error:#}").contains("NOITE_TRANSFER_SOURCE_HOSTS"),
                    "{error:#}"
                );
            },
        );
    }

    #[test]
    fn transfer_import_limits_are_bounded_and_conservative() {
        with_env(&[], || {
            let cfg = Config::from_env().expect("defaults boot");
            assert_eq!(cfg.transfer_import.max_objects, 100_000);
            assert_eq!(cfg.transfer_import.max_bytes, 100 * 1024 * 1024 * 1024);
            assert_eq!(cfg.transfer_import.deadline_secs, 1_800);
        });
        with_env(
            &[
                ("NOITE_TRANSFER_IMPORT_MAX_OBJECTS", "1234"),
                ("NOITE_TRANSFER_IMPORT_MAX_BYTES", "4096"),
                ("NOITE_TRANSFER_IMPORT_DEADLINE_SECS", "900"),
            ],
            || {
                let cfg = Config::from_env().expect("explicit bounds boot");
                assert_eq!(cfg.transfer_import.max_objects, 1234);
                assert_eq!(cfg.transfer_import.max_bytes, 4096);
                assert_eq!(cfg.transfer_import.deadline_secs, 900);
            },
        );
        // A deadline past the stale-claim lease refuses the boot: a live
        // import must not outlive the reclaim window.
        with_env(&[("NOITE_TRANSFER_IMPORT_DEADLINE_SECS", "7200")], || {
            let error = Config::from_env().expect_err("an out-of-lease deadline refuses");
            assert!(
                format!("{error:#}").contains("NOITE_TRANSFER_IMPORT_DEADLINE_SECS"),
                "{error:#}"
            );
        });
        with_env(&[("NOITE_TRANSFER_IMPORT_MAX_OBJECTS", "0")], || {
            let error = Config::from_env().expect_err("zero objects is a boot problem");
            assert!(
                format!("{error:#}").contains("NOITE_TRANSFER_IMPORT_MAX_OBJECTS"),
                "{error:#}"
            );
        });
    }

    /// The `NOITE_R2_*` inputs resolve exactly when the account id and API
    /// token are both set; one-sided configuration is a boot problem, and
    /// `r2` without inputs is a boot problem too — a fleet must never run
    /// on a grant minted by a key the operator did not mean.
    #[test]
    fn r2_temp_config_resolves_only_when_complete() {
        with_env(
            &[
                ("NOITE_R2_ACCOUNT_ID", "acct"),
                ("NOITE_R2_API_TOKEN", "tok"),
            ],
            || {
                let mut problems = Vec::new();
                let cfg = parse_r2_temp_config(
                    ProviderSetting::R2,
                    "https://abc.eu.r2.cloudflarestorage.com",
                    "noite",
                    &mut problems,
                )
                .expect("complete inputs resolve");
                assert!(problems.is_empty());
                assert_eq!(cfg.jurisdiction.as_deref(), Some("eu"));
                assert_eq!(cfg.refresh_after, R2TempMinter::refresh_after(cfg.ttl));
            },
        );
        with_env(&[("NOITE_R2_ACCOUNT_ID", "acct")], || {
            let mut problems = Vec::new();
            assert!(parse_r2_temp_config(
                ProviderSetting::Auto,
                "https://abc.r2.cloudflarestorage.com",
                "noite",
                &mut problems
            )
            .is_none());
            assert!(
                problems.iter().any(|p| p.contains("NOITE_R2_ACCOUNT_ID")),
                "one-sided R2 inputs are a boot problem"
            );
        });
        with_env(&[], || {
            let mut problems = Vec::new();
            assert!(parse_r2_temp_config(
                ProviderSetting::R2,
                "https://abc.r2.cloudflarestorage.com",
                "noite",
                &mut problems
            )
            .is_none());
            assert!(
                problems
                    .iter()
                    .any(|p| p.contains("NOITE_CREDENTIAL_PROVIDER=r2")),
                "explicit r2 without inputs is a boot problem"
            );
        });
        with_env(&[], || {
            let mut problems = Vec::new();
            assert!(parse_r2_temp_config(
                ProviderSetting::Auto,
                "http://rustfs:9000",
                "noite",
                &mut problems
            )
            .is_none());
            assert!(problems.is_empty());
        });
    }
}
