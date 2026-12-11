//! Scoped fleet credentials (SPEC, Scoped credentials).
//!
//! Model: every tenant scope gets keys that can read, write and list only
//! its own prefix — `fleets/{slug}/` for an app, `envs/{slug}/{label}/` for
//! a preview environment — so an environment's keys never reach
//! production's and no fleet reaches another app's. The runner keeps the root
//! keys for its own work (deploys, purges, renames, telemetry, snapshots).
//!
//! Where the keys come from is [`Credentials`], resolved once at boot from
//! `NOITE_CREDENTIAL_PROVIDER`:
//!
//! - **scoped**: a [`CredentialProvider`] mints one key per scope through
//!   the store's own IAM ([`MinioAdmin`] for MinIO and RustFS, [`AwsIam`]
//!   for AWS) or Cloudflare's temporary-credentials API ([`R2Temp`] for R2,
//!   whose grants also carry the session token fleets need).
//! - **root**: no provider. Fleets keep the root keys exactly as before and
//!   release commands run only in `single` tenancy. Explicit, surfaced in
//!   the boot log, `/ready`, the isolation status and `make doctor`. Never
//!   reachable in `hosted` tenancy: boot refuses it and a fleet spawn asks
//!   for scoped keys.
//!
//! Lifecycle: a key is minted lazily by [`ensure`] the first time a scope
//! needs one (app create, its first fleet spawn or deploy — an install that
//! predates this gets its keys with no manual step) and superseded when the
//! scope's prefix moves (rename), the store changes, or the row no longer
//! decrypts. A key is never deleted in place: it is marked `revoking` and
//! [`sweep`] deletes it at the store, retrying until the store accepts. A
//! scope whose prefix still has an unrevoked key refuses to mint, so a
//! recreated slug never shares a prefix with a key that outlived its app.
//!
//! Two consumers, two rules:
//! - **Tenant processes** (release scripts run tenant code with the key in
//!   their env): scoped keys; root keys only with `NOITE_TENANCY=single`.
//!   See [`tenant_process_credentials`].
//! - **Fleets** (cello holds the key in its own process; Worker code cannot
//!   read the process env): the scope's own key, else root in `root` mode —
//!   except `hosted`, which refuses root (boot and this spawn path).
//!   See [`fleet_credentials`].
//!
//! Rows are AES-256-GCM under a context-separated subkey of the instance
//! master key (`NOITE_MASTER_KEY` or the generated `master.key`, via
//! [`crate::host::master_key`]) with the scope as associated data, so the
//! bucket snapshot is not a key dump and a row copied onto another scope
//! does not decrypt. A row that no longer opens under the loaded key is
//! never silently re-sealed: the caller gets [`CredentialError::NeedsReissue`]
//! and the operator runs the explicit [`reissue_undecryptable`] path.

#[path = "credentials_aws.rs"]
mod aws;
#[path = "credentials_minio.rs"]
mod minio;
#[path = "credentials_r2.rs"]
mod r2;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use crate::config::{Config, Tenancy};
use crate::db;
use crate::host::master_key::{self, MasterKey};
use crate::models::{App, Environment};
use futures::future::BoxFuture;
use sha2::Sha256;

pub use aws::AwsIam;
pub use minio::MinioAdmin;
pub use r2::{
    r2_jurisdiction, R2Temp, R2TempConfig, R2TempMinter, DEFAULT_API_BASE as R2_DEFAULT_API_BASE,
};

/// One key triple handed to a fleet or a release command. The session token
/// is `None` for long-lived IAM keys and `Some` for R2 temporary
/// credentials, which are unusable without it.
#[derive(Clone, PartialEq, Eq)]
pub struct AppCredentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

/// Secrets never reach logs: a `Debug` that printed the secret would leak it
/// through any `{:?}` on a fleet spec, deploy error or test failure.
impl std::fmt::Debug for AppCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppCredentials")
            .field("access_key", &self.access_key)
            .field("secret_key", &"[redacted]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// A key a provider just created. `handle` is what
/// [`CredentialProvider::revoke`] needs to delete it (the IAM user name, the
/// service account's access key).
#[derive(Clone)]
pub struct MintedKey {
    pub handle: String,
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for MintedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintedKey")
            .field("handle", &self.handle)
            .field("access_key", &self.access_key)
            .field("secret_key", &"[redacted]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// The store's own IAM: creates and deletes keys limited to one prefix,
/// lists the principals this runner manages for the orphan sweep, and
/// carries the install tag that keeps two installs sharing a store (or an
/// AWS account) from revoking each other's live keys.
pub trait CredentialProvider: Send + Sync {
    /// Short name for status lines and the stored row (`rustfs`, `minio`, `aws`).
    fn name(&self) -> &'static str;
    /// This install's tag ([`install_tag`]): minting stamps it into every
    /// principal (the IAM path and user name on AWS, the canned-policy name
    /// on MinIO/RustFS) and listing requires it back, so a principal minted
    /// by another install — or by this install before tags existed — never
    /// matches. It is not secret.
    fn install_tag(&self) -> &str;
    /// A new key that can read, write and list only `prefix` (it ends with
    /// `/`) in `bucket`: see [`prefix_policy`].
    fn mint<'a>(
        &'a self,
        bucket: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<MintedKey>>;
    /// Delete the key `handle` names. A key that is already gone is success.
    /// Takes the handle as minted (old-format handles included): revoke,
    /// rename and delete paths work by handle for keys minted before tags.
    fn revoke<'a>(&'a self, handle: &'a str) -> BoxFuture<'a, anyhow::Result<()>>;
    /// Whether `handle` names a principal this runner could have minted
    /// (name/shape check only — the install binding lives where the listing
    /// returns it: the IAM path on AWS, the attached policy on MinIO).
    /// The orphan sweep revokes only these — never foreign users or the
    /// operator's own keys, even when the listing returns them.
    fn manages(&self, handle: &str) -> bool;
    /// Every managed principal currently at the store, each already
    /// install-bound (path on AWS, attached policy on MinIO): anything else
    /// the store returns is excluded here, not revoked. A listing failure
    /// surfaces as `Err` so the sweep revokes nothing (fail-safe).
    fn list_managed<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Vec<String>>>;
}

/// The IAM policy every provider attaches: objects under `prefix` (including
/// multipart completion on them), listings only with a `prefix` condition
/// inside them (including in-progress multipart uploads), and the bucket's
/// location (SDKs ask for it). No bucket-wide listing and no HEAD on the
/// bucket: both would reveal other apps' key names.
pub fn prefix_policy(bucket: &str, prefix: &str) -> String {
    serde_json::json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Action": [
                    "s3:GetObject",
                    "s3:PutObject",
                    "s3:DeleteObject",
                    "s3:AbortMultipartUpload",
                    "s3:ListMultipartUploadParts",
                    "s3:CompleteMultipartUpload",
                ],
                "Effect": "Allow",
                "Resource": [format!("arn:aws:s3:::{bucket}/{prefix}*")],
                "Sid": "PrefixObjects",
            },
            {
                "Action": ["s3:ListBucket", "s3:ListBucketMultipartUploads"],
                "Condition": {"StringLike": {"s3:prefix": [format!("{prefix}*")]}},
                "Effect": "Allow",
                "Resource": [format!("arn:aws:s3:::{bucket}")],
                "Sid": "PrefixList",
            },
            {
                "Action": ["s3:GetBucketLocation"],
                "Effect": "Allow",
                "Resource": [format!("arn:aws:s3:::{bucket}")],
                "Sid": "BucketLocation",
            },
        ],
    })
    .to_string()
}

/// `NOITE_CREDENTIAL_PROVIDER`: `r2` mints Cloudflare R2 temporary
/// credentials per scope ([`R2Temp`]); `auto` picks it when the endpoint is
/// an R2 one and the Cloudflare inputs are configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderSetting {
    /// The bundled RustFS is scoped; any other store is identified at boot —
    /// RustFS by its health endpoint, anything else by the MinIO admin probe
    /// ([`detect`]) — and AWS stays on root keys unless asked. An R2
    /// endpoint with the Cloudflare inputs set resolves to [`R2Temp`].
    Auto,
    Root,
    Minio,
    /// A RustFS at any endpoint: the RustFS policy (the MinIO policy minus
    /// `s3:CompleteMultipartUpload`, which RustFS 1.0.x rejects at create
    /// time). Prefer it over `minio` for RustFS: the `minio` label mints the
    /// full policy the store refuses, so every tenant scope fails at its
    /// first spawn or deploy.
    Rustfs,
    Aws,
    R2,
}

impl ProviderSetting {
    /// Unset or blank is `auto`; anything unknown is a boot problem.
    pub fn parse(raw: Option<&str>, problems: &mut Vec<String>) -> Self {
        match raw.map(str::trim).filter(|v| !v.is_empty()) {
            None | Some("auto") => Self::Auto,
            Some("root") => Self::Root,
            Some("minio") => Self::Minio,
            Some("rustfs") => Self::Rustfs,
            Some("aws") => Self::Aws,
            Some("r2") => Self::R2,
            Some(other) => {
                problems.push(format!(
                    "NOITE_CREDENTIAL_PROVIDER must be auto, minio, rustfs, aws, r2 or root, got {other:?}"
                ));
                Self::Auto
            }
        }
    }
}

/// The image's own store: its root keys are the bundled RustFS admin.
pub const BUNDLED_ENDPOINT: &str = "http://rustfs:9000";

/// Root S3 access the providers act with.
#[derive(Clone)]
pub struct StoreAccess {
    /// The endpoint requests and provider detection use: no userinfo.
    pub endpoint: String,
    /// The endpoint as configured, which the install tag hashes, so the
    /// tag stays what it was before userinfo stopped being used
    /// (`Config::s3_endpoint_as_configured`).
    pub identity_endpoint: String,
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
}

impl StoreAccess {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            endpoint: cfg.s3_endpoint.clone(),
            identity_endpoint: cfg.s3_endpoint_as_configured.clone(),
            region: cfg.aws_region.clone(),
            access_key: cfg.aws_access_key_id.clone(),
            secret_key: cfg.aws_secret_access_key.clone(),
        }
    }
}

/// Where tenant keys come from, resolved from [`ProviderSetting`].
#[derive(Clone)]
pub enum Credentials {
    /// Fleets and (`single` only) release commands hold the root keys.
    Root { reason: String },
    /// One key per scope from the store's IAM.
    Scoped(Arc<dyn CredentialProvider>),
    /// `auto` against an unknown store: boot probes it with [`detect`] once
    /// the bucket answers, before any fleet spawns.
    Detect,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary())
    }
}

fn endpoint_host(endpoint: &str) -> String {
    reqwest::Url::parse(endpoint)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

impl Credentials {
    /// Resolve the setting from configuration alone; only `auto` against an
    /// unknown store is left to [`detect`]. `bucket` feeds the install tag:
    /// the tag must survive DB loss, so it derives from the configured
    /// store, never from a row.
    pub fn configure(setting: ProviderSetting, store: &StoreAccess, bucket: &str) -> Self {
        Self::configure_with_r2(setting, store, bucket, None)
    }

    /// [`configure`](Self::configure) with the Cloudflare inputs attached:
    /// explicit `r2` — and `auto` on an R2 endpoint — resolve to [`R2Temp`]
    /// when `r2` is `Some`. `config.rs` validates the inputs and reports
    /// problems at boot; a `None` here (or a minter that refuses to build)
    /// fails safe to root with the reason, exactly like an unconfigured AWS.
    pub fn configure_with_r2(
        setting: ProviderSetting,
        store: &StoreAccess,
        bucket: &str,
        r2: Option<R2TempConfig>,
    ) -> Self {
        let host = endpoint_host(&store.endpoint);
        let r2_scoped = |config: R2TempConfig| match R2Temp::new(store.clone(), bucket, config) {
            Ok(provider) => Self::Scoped(Arc::new(provider)),
            Err(error) => Self::Root {
                reason: format!("R2 temporary-credentials provider refused: {error:#}"),
            },
        };
        match setting {
            ProviderSetting::Root => Self::Root {
                reason: "NOITE_CREDENTIAL_PROVIDER=root".into(),
            },
            ProviderSetting::Minio => {
                Self::Scoped(Arc::new(MinioAdmin::minio(store.clone(), bucket)))
            }
            ProviderSetting::Rustfs => {
                Self::Scoped(Arc::new(MinioAdmin::rustfs(store.clone(), bucket)))
            }
            ProviderSetting::Aws => Self::Scoped(Arc::new(AwsIam::new(store.clone(), bucket))),
            ProviderSetting::R2 => match r2 {
                Some(config) => r2_scoped(config),
                None => Self::Root {
                    reason: "NOITE_CREDENTIAL_PROVIDER=r2 needs NOITE_R2_ACCOUNT_ID, \
                        NOITE_R2_API_TOKEN and NOITE_R2_PARENT_ACCESS_KEY_ID"
                        .into(),
                },
            },
            ProviderSetting::Auto if store.endpoint.trim_end_matches('/') == BUNDLED_ENDPOINT => {
                Self::Scoped(Arc::new(MinioAdmin::rustfs(store.clone(), bucket)))
            }
            ProviderSetting::Auto if host.ends_with(".r2.cloudflarestorage.com") => match r2 {
                Some(config) => r2_scoped(config),
                None => Self::Root {
                    reason: "Cloudflare R2 has no long-lived prefix-scoped keys; \
                        set NOITE_R2_ACCOUNT_ID and NOITE_R2_API_TOKEN for temporary credentials, \
                        or see the operator docs for the bucket-per-app alternative"
                        .into(),
                },
            },
            ProviderSetting::Auto
                if host.ends_with(".amazonaws.com") || host == "amazonaws.com" =>
            {
                Self::Root {
                    reason: "AWS S3 needs NOITE_CREDENTIAL_PROVIDER=aws and an IAM-capable key"
                        .into(),
                }
            }
            ProviderSetting::Auto => Self::Detect,
        }
    }

    pub fn is_scoped(&self) -> bool {
        matches!(self, Self::Scoped(_))
    }

    /// One line for logs, `/ready` and doctor: `scoped (rustfs)` or
    /// `root (<why>)`.
    pub fn summary(&self) -> String {
        match self {
            Self::Root { reason } => format!("root ({reason})"),
            Self::Scoped(provider) => format!("scoped ({})", provider.name()),
            Self::Detect => "undetected".into(),
        }
    }
}

/// `auto` against an unknown store: a RustFS at any endpoint gets the
/// RustFS policy, identified by the evidence it gives rather than its
/// hostname (the literal-`rustfs:9000` shortcut in [`Credentials::configure`]
/// only skips this hop for the bundled store, which is known without I/O).
/// Anything else falls through to the MinIO admin probe: the store speaks
/// it → scoped with the MinIO policy; a definite no → root with the reason.
/// Keys the store refuses fail the boot instead of silently downgrading
/// every fleet to root, because the answer decides what every fleet holds.
///
/// Fail-safe in both directions: an inconclusive identification keeps the
/// previous behaviour (the admin probe) with a warning naming the explicit
/// `rustfs` setting, and a store that merely *claims* RustFS can only narrow
/// tenant keys — the RustFS policy is the MinIO policy minus
/// `s3:CompleteMultipartUpload` ([`prefix_policy`]), so the spoofed policy
/// grants strictly less, never more.
pub async fn detect(store: &StoreAccess, bucket: &str) -> anyhow::Result<Credentials> {
    if identify_rustfs(store).await {
        tracing::info!(
            endpoint = %store.endpoint,
            "store identifies as RustFS; scoping tenant keys with the RustFS policy"
        );
        return Ok(Credentials::Scoped(Arc::new(MinioAdmin::rustfs(
            store.clone(),
            bucket,
        ))));
    }
    tracing::warn!(
        endpoint = %store.endpoint,
        "could not confirm the store is RustFS; probing the MinIO admin API — \
         if this store is RustFS, set NOITE_CREDENTIAL_PROVIDER=rustfs so tenant \
         keys mint with the RustFS policy"
    );
    let admin = MinioAdmin::minio(store.clone(), bucket);
    match admin.probe().await? {
        Ok(()) => Ok(Credentials::Scoped(Arc::new(admin))),
        Err(why) => Ok(Credentials::Root {
            reason: format!("{} answers no MinIO admin API ({why})", store.endpoint),
        }),
    }
}

/// Cap for response bodies the runner reads only for identification or
/// diagnostics (never for data it needs whole): the health body is a few
/// hundred bytes. Anything past the cap is not evidence, and the read must
/// not stream forever on a hostile or broken endpoint — only the request
/// timeout would stop it.
pub(crate) const BODY_READ_CAP: usize = 64 * 1024;

/// The health path every MinIO-family store answers without credentials;
/// RustFS names itself in the JSON body (`{"service":"rustfs-endpoint",…}`,
/// recorded from the pinned image), MinIO answers `{}`.
const RUSTFS_HEALTH_PATH: &str = "/minio/health/live";

/// Whether a health-endpoint body identifies a RustFS: the `service` field
/// names it. Pure so tests pin the shape without a server.
pub(crate) fn is_rustfs_health_body(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("service")?.as_str().map(str::to_string))
        .is_some_and(|service| service.to_ascii_lowercase().contains("rustfs"))
}

/// Read at most `cap` body bytes. Rejects up front when `content-length`
/// exceeds the cap, then stops a chunked stream once the accumulated bytes
/// pass it — a post-read length check would not bound chunked streaming.
pub(crate) async fn bounded_body(
    mut resp: reqwest::Response,
    cap: usize,
) -> anyhow::Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > cap as u64 {
            anyhow::bail!("response body declares {len} bytes (cap {cap})");
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        out.extend_from_slice(&chunk);
        if out.len() > cap {
            anyhow::bail!("response body exceeds {cap} bytes");
        }
    }
    Ok(out)
}

/// Identify a RustFS at any endpoint by the evidence it gives: the
/// unauthenticated health endpoint names the server in its body. Bounded
/// (five seconds and [`BODY_READ_CAP`] bytes — detection runs once at boot
/// and must neither stall it nor buffer a hostile stream), deterministic,
/// and `false` on anything unexpected — a transport failure, a non-2xx
/// status, an over-cap or unreadable body, an unmarked body — so
/// identification fails safe into the MinIO admin probe.
async fn identify_rustfs(store: &StoreAccess) -> bool {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let url = format!(
        "{}{RUSTFS_HEALTH_PATH}",
        store.endpoint.trim_end_matches('/')
    );
    let Ok(resp) = client.get(&url).send().await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let Ok(body) = bounded_body(resp, BODY_READ_CAP).await else {
        return false;
    };
    is_rustfs_health_body(&body)
}

/// One tenant scope: what a key is minted for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    App {
        app_id: String,
        slug: String,
    },
    Environment {
        env_id: String,
        app_id: String,
        slug: String,
        label: String,
    },
}

impl Scope {
    pub fn app(app: &App) -> Self {
        Self::App {
            app_id: app.id.clone(),
            slug: app.slug.clone(),
        }
    }

    pub fn environment(env: &Environment) -> Self {
        Self::Environment {
            env_id: env.id.clone(),
            app_id: env.app_id.clone(),
            slug: env.app_slug.clone(),
            label: env.label.clone(),
        }
    }

    /// Row key and the ciphertext's associated data.
    pub fn key(&self) -> String {
        match self {
            Self::App { app_id, .. } => format!("app:{app_id}"),
            Self::Environment { env_id, .. } => format!("env:{env_id}"),
        }
    }

    pub fn app_id(&self) -> &str {
        match self {
            Self::App { app_id, .. } | Self::Environment { app_id, .. } => app_id,
        }
    }

    /// The bucket prefix the key reaches, matching `Config::fleets_uri` and
    /// `Config::envs_uri`. The trailing `/` keeps `fleets/a/` off
    /// `fleets/ab/`.
    pub fn prefix(&self) -> String {
        match self {
            Self::App { slug, .. } => format!("fleets/{slug}/"),
            Self::Environment { slug, label, .. } => format!("envs/{slug}/{label}/"),
        }
    }
}

/// Seal contexts: one master-key subkey per table, so a row copied across
/// tables (or onto another scope) never opens. The scope stays the AAD in
/// both, namespaced for the token table exactly as before (`op:<scope>`).
const SCOPED_CTX: &str = "scoped-credential-v1";
const OPERATOR_CTX: &str = "operator-token-v1";

/// A sealed row that no longer opens under the loaded instance master key.
/// Returned — never auto-migrated — so a KEK change cannot silently
/// re-seal rows: the operator runs [`reissue_undecryptable`] explicitly,
/// which revokes by the plaintext handle and only then lets the next call
/// mint fresh.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error(
        "stored credential for scope {scope} does not open under the instance master key; \
         run the explicit reissue path (host::credentials::reissue_undecryptable) to revoke and re-mint it"
    )]
    NeedsReissue { scope: String },
}

fn encrypt(
    master: &MasterKey,
    ctx: &str,
    aad: &str,
    plaintext: &str,
) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let sealed = master_key::seal(master, ctx, aad, plaintext.as_bytes())
        .map_err(|e| anyhow::anyhow!("credential seal failed: {e}"))?;
    Ok((sealed.nonce.to_vec(), sealed.ciphertext))
}

fn decrypt(
    master: &MasterKey,
    ctx: &str,
    aad: &str,
    nonce: &[u8],
    ct: &[u8],
) -> anyhow::Result<String> {
    let nonce: [u8; 12] = nonce
        .try_into()
        .map_err(|_| anyhow::anyhow!("credential nonce is not 96-bit"))?;
    let sealed = master_key::Sealed {
        nonce,
        ciphertext: ct.to_vec(),
    };
    let pt = master_key::open(master, ctx, aad, &sealed)
        .map_err(|e| anyhow::anyhow!("credential open failed: {e}"))?;
    String::from_utf8(pt).map_err(|_| anyhow::anyhow!("credential plaintext is not UTF-8"))
}

/// This install's tag: a short, stable hash of the configured store (the S3
/// endpoint identity plus the bucket name; for AWS the bucket and region,
/// which the endpoint already carries). Computed at boot from configuration
/// alone so it survives DB loss — the sweep exists because the DB can be
/// lost, so the tag must never live in a row. It is not secret: it appears
/// in IAM paths and user names, policy names, `/ready` and doctor output.
///
/// Minting stamps the tag into every principal and listing requires it back,
/// so two installs sharing a store (or an AWS account) never match each
/// other's live keys. Keys minted before tags (alpha.8) carry no tag and
/// never match: the safe direction — the sweep never revokes them, while
/// revoke/rename/delete by handle keep working for them.
///
/// Spelling never re-tags one store: surrounding whitespace, case, a
/// trailing slash and the scheme's default port (`:80`, `:443`) are
/// normalized away. A real endpoint, bucket or region change does change
/// the tag. Old keys then read as foreign (never revoked by the sweep);
/// point the install back or delete them at the store by hand.
pub fn install_tag(endpoint: &str, bucket: &str, region: &str) -> String {
    use sha2::Digest;
    let normalized = normalized_endpoint(endpoint);
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    hasher.update(b"|");
    hasher.update(bucket.trim().as_bytes());
    hasher.update(b"|");
    hasher.update(region.trim().to_ascii_lowercase().as_bytes());
    let digest = hasher.finalize();
    hex_encode(&digest)[..8].to_string()
}

/// Which store a key lives in: a key minted against another provider,
/// endpoint or bucket is not one this runner can use or revoke. Built from
/// the endpoint as configured, like the install tag, so rows stored before
/// userinfo stopped being used still match and still get revoked.
fn store_id(cfg: &Config, provider: &dyn CredentialProvider) -> String {
    format!(
        "{}|{}|{}",
        provider.name(),
        cfg.s3_endpoint_as_configured.trim_end_matches('/'),
        cfg.s3_bucket
    )
}

/// Store identity for a one-operation transfer credential. Unlike tenant
/// keys, the scratch bucket is part of the identity, so two scratch buckets
/// on one endpoint never share a cleanup/revocation row.
fn scratch_store_id(cfg: &Config, provider: &dyn CredentialProvider, bucket: &str) -> String {
    format!(
        "{}|{}|{}",
        provider.name(),
        cfg.s3_endpoint_as_configured.trim_end_matches('/'),
        bucket
    )
}

/// Endpoint spelling normalized the same way for install tags and scratch
/// identity: whitespace, case, a trailing slash and an HTTP(S) default port
/// do not change the store.
fn normalized_endpoint(endpoint: &str) -> String {
    let lowered = endpoint.trim().trim_end_matches('/').to_ascii_lowercase();
    if let Some(host) = lowered.strip_prefix("http://") {
        format!("http://{}", host.strip_suffix(":80").unwrap_or(host))
    } else if let Some(host) = lowered.strip_prefix("https://") {
        format!("https://{}", host.strip_suffix(":443").unwrap_or(host))
    } else {
        lowered
    }
}

/// Why a stored transfer scratch row cannot be trusted against today's
/// configuration. Every field is derived from the row's own `scope` plus the
/// configured scratch store; a mismatch must keep the row and its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScratchIdentityError {
    /// No dedicated scratch store is configured.
    MissingScratch,
    /// The runner is not on a scoped credential provider.
    NotScoped,
    /// The row's `transfer:<app>:<operation>` scope is malformed.
    MalformedScope,
    /// The row names a different app than its scope.
    AppMismatch { expected: String, stored: String },
    /// The row's exact prefix is not today's derived operation prefix.
    PrefixMismatch { expected: String, stored: String },
    /// The row was minted in another provider/endpoint/bucket.
    StoreMismatch { expected: String, stored: String },
    /// `NOITE_TRANSFER_SCRATCH_ENDPOINT` no longer matches the scoped
    /// provider's actual endpoint.
    EndpointMismatch { scratch: String, provider: String },
}

impl std::fmt::Display for ScratchIdentityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingScratch => {
                f.write_str("no dedicated D1 scratch store is configured")
            }
            Self::NotScoped => {
                f.write_str("the runner is not on a scoped credential provider")
            }
            Self::MalformedScope => {
                f.write_str("the transfer scratch scope is malformed")
            }
            Self::AppMismatch { expected, stored } => write!(
                f,
                "the scratch row names app {stored:?}, but its scope names {expected:?}"
            ),
            Self::PrefixMismatch { expected, stored } => write!(
                f,
                "the scratch row's prefix {stored:?} is not today's exact operation prefix {expected:?}"
            ),
            Self::StoreMismatch { expected, stored } => write!(
                f,
                "the scratch row was minted in store {stored:?}, not today's {expected:?}"
            ),
            Self::EndpointMismatch { scratch, provider } => write!(
                f,
                "NOITE_TRANSFER_SCRATCH_ENDPOINT {scratch:?} does not match the scoped provider's endpoint {provider:?}"
            ),
        }
    }
}

impl std::error::Error for ScratchIdentityError {}

/// The exact identity a `transfer:<app>:<operation>` scope must have under
/// the current configuration. No row is read here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScratchIdentity {
    pub(crate) operation_id: String,
    pub(crate) app_id: String,
    pub(crate) prefix: String,
    pub(crate) store: String,
}

pub(crate) fn expected_transfer_scratch(
    cfg: &Config,
    scope: &str,
) -> Result<ScratchIdentity, ScratchIdentityError> {
    let scratch = cfg
        .transfer_scratch
        .as_ref()
        .ok_or(ScratchIdentityError::MissingScratch)?;
    let Credentials::Scoped(provider) = &cfg.credentials else {
        return Err(ScratchIdentityError::NotScoped);
    };
    let scratch_endpoint = normalized_endpoint(&scratch.endpoint);
    let provider_endpoint = normalized_endpoint(&cfg.s3_endpoint);
    if scratch_endpoint != provider_endpoint {
        return Err(ScratchIdentityError::EndpointMismatch {
            scratch: scratch_endpoint,
            provider: provider_endpoint,
        });
    }
    let rest = scope
        .strip_prefix("transfer:")
        .ok_or(ScratchIdentityError::MalformedScope)?;
    let (app_id, operation_id) = rest
        .split_once(':')
        .filter(|(app, operation)| {
            !app.is_empty() && !operation.is_empty() && !operation.contains(':')
        })
        .ok_or(ScratchIdentityError::MalformedScope)?;
    if crate::host::transfer_d1::validate_operation_id(operation_id).is_err() {
        return Err(ScratchIdentityError::MalformedScope);
    }
    let prefix = format!(
        "{}/d1-verify/{operation_id}/",
        scratch.prefix.trim_end_matches('/')
    );
    let store = scratch_store_id(cfg, provider.as_ref(), &scratch.bucket);
    Ok(ScratchIdentity {
        operation_id: operation_id.to_string(),
        app_id: app_id.to_string(),
        prefix,
        store,
    })
}

/// Validate one persisted transfer scratch row against today's exact
/// configuration. This is the one check request cleanup, the stale sweep and
/// the revoking retry share before any reap, mark or revoke. Ordinary tenant
/// rows never pass through it.
pub(crate) fn transfer_scratch_identity(
    cfg: &Config,
    row: &db::ScopedCredential,
) -> Result<ScratchIdentity, ScratchIdentityError> {
    let expected = expected_transfer_scratch(cfg, &row.scope)?;
    if row.app_id != expected.app_id {
        return Err(ScratchIdentityError::AppMismatch {
            expected: expected.app_id,
            stored: row.app_id.clone(),
        });
    }
    if row.prefix != expected.prefix {
        return Err(ScratchIdentityError::PrefixMismatch {
            expected: expected.prefix,
            stored: row.prefix.clone(),
        });
    }
    if row.store != expected.store {
        return Err(ScratchIdentityError::StoreMismatch {
            expected: expected.store,
            stored: row.store.clone(),
        });
    }
    Ok(expected)
}

fn root_keys(cfg: &Config) -> AppCredentials {
    AppCredentials {
        access_key: cfg.aws_access_key_id.clone(),
        secret_key: cfg.aws_secret_access_key.clone(),
        session_token: None,
    }
}

fn unresolved() -> anyhow::Error {
    anyhow::anyhow!(
        "credential provider not resolved (NOITE_CREDENTIAL_PROVIDER=auto needs the boot probe)"
    )
}

/// Keys for a tenant fleet's cello: the scope's own key, or the root keys
/// when the install runs the `root` provider. `hosted` never hands a fleet
/// the root keys — the boot refuses that provider, and this is the last
/// guard for a fleet spawn on an install that somehow got past it.
pub async fn fleet_credentials(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    scope: &Scope,
) -> anyhow::Result<AppCredentials> {
    match &cfg.credentials {
        Credentials::Scoped(provider) => ensure(pool, cfg, provider.as_ref(), scope).await,
        Credentials::Root { reason } if cfg.tenancy.is_hosted() => Err(anyhow::anyhow!(
            "NOITE_TENANCY=hosted refuses the root bucket keys for a fleet ({reason}); \
             scoped credentials are required"
        )),
        Credentials::Root { .. } => Ok(root_keys(cfg)),
        Credentials::Detect => Err(unresolved()),
    }
}

/// Keys for a process that runs tenant code (the release command): the
/// scope's own key; root keys only in `single` tenancy. `None` = no safe key
/// exists and the caller must not run the tenant process with bucket access.
pub async fn tenant_process_credentials(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    scope: &Scope,
) -> anyhow::Result<Option<AppCredentials>> {
    match &cfg.credentials {
        Credentials::Scoped(provider) => {
            ensure(pool, cfg, provider.as_ref(), scope).await.map(Some)
        }
        Credentials::Root { .. } if cfg.tenancy == Tenancy::Single => Ok(Some(root_keys(cfg))),
        Credentials::Root { .. } => Ok(None),
        Credentials::Detect => Err(unresolved()),
    }
}

/// A one-operation scratch key for detached D1 verification. Unlike a
/// tenant scope, this is not an app/environment prefix: the caller names a
/// dedicated scratch bucket and the exact `.../d1-verify/<operation-id>/`
/// prefix, and the child Cello process receives only that key. The runner's
/// control credentials are used to mint and to sign the versioning probe;
/// they never reach the child.
///
/// The row is recorded before the credentials are returned, so a crash can
/// leave no key the orphan sweep would consider foreign. A retry with the same
/// scope reuses the live row only when its persisted app/prefix/store equal
/// today's exact derivation; a changed scratch configuration refuses the mint
/// and keeps the old row (and its bytes) instead of revoking it.
pub async fn transfer_scratch_credentials(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    app_id: &str,
    scope_key: &str,
    bucket: &str,
    prefix: &str,
) -> anyhow::Result<AppCredentials> {
    if !scope_key.starts_with("transfer:") {
        anyhow::bail!("a transfer scratch scope must start with `transfer:`");
    }
    if bucket.is_empty() || !prefix.ends_with('/') || prefix.trim_end_matches('/').is_empty() {
        anyhow::bail!("a transfer scratch grant needs a bucket and an exact operation prefix");
    }
    let Credentials::Scoped(provider) = &cfg.credentials else {
        anyhow::bail!(
            "detached D1 verification needs a scoped credential provider; {}",
            cfg.credentials.summary()
        );
    };
    if provider.name() == "r2" {
        // R2 temporary credentials are minted for the configured bucket and
        // cannot be revoked individually; they cannot safely scope a
        // dedicated scratch bucket.
        anyhow::bail!(
            "R2 temporary credentials cannot target a dedicated D1 scratch bucket; use a MinIO/RustFS/AWS scoped provider for the scratch store"
        );
    }
    let store = scratch_store_id(cfg, provider.as_ref(), bucket);
    // The requested grant must be today's exact identity for this scope.
    // A changed prefix/endpoint/bucket is never a reason to revoke the row
    // that still names the old location.
    let expected = expected_transfer_scratch(cfg, scope_key)?;
    if expected.app_id != app_id || expected.prefix != prefix || expected.store != store {
        anyhow::bail!(
            "the requested scratch grant ({app_id:?}, {prefix:?}, {store:?}) is not today's exact identity ({:?}, {:?}, {:?}); restore the prior scratch configuration",
            expected.app_id,
            expected.prefix,
            expected.store
        );
    }
    let _guard = db::mutate_fence().await;
    if db::transfer_cleanup_claimed(pool, scope_key).await? {
        anyhow::bail!("an operator cleanup owns {prefix}; retry after it settles");
    }

    if let Some(row) = db::scoped_credential(pool, scope_key).await? {
        // A row whose persisted identity does not match today's exact grant is
        // drift, not a stale key to replace: keep it (and its bytes) until
        // the operator restores the prior scratch config.
        transfer_scratch_identity(cfg, &row)?;
        match row.state {
            db::ScopedCredentialState::Live => {
                // A retry of the same operation: reuse only when the live
                // row still names exactly this prefix and store.
                let master = cfg.require_master_key()?;
                match decrypt(master, SCOPED_CTX, scope_key, &row.nonce, &row.ciphertext)
                    .and_then(|json| Ok(serde_json::from_str::<StoredKey>(&json)?))
                {
                    Ok(key) => {
                        // The durable owner check doubles as the lease
                        // refresh: a retry adopting an old row is no longer
                        // stale.
                        db::touch_scoped_credential(pool, scope_key).await?;
                        return Ok(AppCredentials {
                            access_key: key.access_key,
                            secret_key: key.secret_key,
                            session_token: key.session_token,
                        });
                    }
                    Err(_) => {
                        return Err(CredentialError::NeedsReissue {
                            scope: scope_key.to_string(),
                        }
                        .into())
                    }
                }
            }
            db::ScopedCredentialState::Revoking => anyhow::bail!(
                "a prior transfer scratch key for this scope is still revoking; retry after its cleanup settles"
            ),
        }
    }

    // No key may still reach this exact prefix. A revoking row is a teardown
    // this runner already owns: finish it before minting. A live row under a
    // different scope is another attempt's work; refuse rather than revoke it
    // out from under a running verifier. Every row must also prove its own
    // scope + today's exact prefix before any revoke.
    for row in db::scoped_credentials_for_prefix(pool, prefix).await? {
        transfer_scratch_identity(cfg, &row).map_err(|error| {
            anyhow::anyhow!(
                "a transfer scratch row reaching {prefix} does not match its exact scope ({error}); keep it and restore the prior scratch configuration"
            )
        })?;
        if row.state == db::ScopedCredentialState::Live {
            anyhow::bail!(
                "a live scoped key already reaches {prefix}; refusing to mint a second one"
            );
        }
        revoke_row(pool, provider.as_ref(), &row).await?;
    }

    let minted = provider
        .mint(bucket, prefix)
        .await
        .map_err(|e| anyhow::anyhow!("mint transfer scratch key for {prefix}: {e:#}"))?;
    if minted.access_key == cfg.aws_access_key_id {
        let _ = provider.revoke(&minted.handle).await;
        anyhow::bail!(
            "{} returned the root access key for {prefix}",
            provider.name()
        );
    }
    let json = serde_json::to_string(&StoredKey {
        access_key: minted.access_key.clone(),
        secret_key: minted.secret_key.clone(),
        session_token: minted.session_token.clone(),
    })?;
    let (nonce, ciphertext) = encrypt(cfg.require_master_key()?, SCOPED_CTX, scope_key, &json)?;
    let row = db::NewScopedCredential {
        app_id,
        ciphertext: &ciphertext,
        handle: &minted.handle,
        nonce: &nonce,
        prefix,
        scope: scope_key,
        store: &store,
    };
    if let Err(error) = db::insert_scoped_credential(pool, &row).await {
        // Unrecorded, the key could never be revoked: delete it now.
        if let Err(revoke) = provider.revoke(&minted.handle).await {
            tracing::error!(
                handle = %minted.handle,
                prefix = %prefix,
                error = %format!("{revoke:#}"),
                "minted a transfer scratch key that could not be stored or revoked; delete it at the store"
            );
        }
        return Err(error.into());
    }
    tracing::info!(scope = %scope_key, prefix = %prefix, provider = provider.name(), "minted transfer scratch key");
    Ok(AppCredentials {
        access_key: minted.access_key,
        secret_key: minted.secret_key,
        session_token: minted.session_token,
    })
}

/// Revoke a transfer scratch key after verification or cleanup. The exact
/// scope row (live or already `revoking`) must still match today's app,
/// operation prefix, endpoint and store before it is marked; a mismatch keeps
/// the row and its bytes for the prior configuration. Marks the row first so
/// the existing sweep retries a store failure.
pub async fn release_transfer_scratch(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    scope_key: &str,
) -> anyhow::Result<()> {
    // Holding the mint fence from the exact-row read through the store delete
    // keeps a retry from re-minting this scope between our identity check and
    // the revoke. The row may already be `revoking`: that is the same
    // obligation, and an identity mismatch keeps it for the old config.
    let _guard = db::mutate_fence().await;
    let Some(row) = db::scoped_credential(pool, scope_key).await? else {
        return Ok(());
    };
    transfer_scratch_identity(cfg, &row)?;
    let Credentials::Scoped(provider) = &cfg.credentials else {
        anyhow::bail!(
            "transfer scratch key {} has a valid identity but no scoped provider is configured",
            row.handle
        );
    };
    if row.state == db::ScopedCredentialState::Live {
        db::mark_scoped_credential_revoking(pool, &row.handle).await?;
    }
    revoke_row(pool, provider.as_ref(), &row).await
}

/// The prefix the scope names *today*, read from the current app row (and,
/// for an environment scope, the current environment row). `None` when the
/// app — or that environment — no longer exists. A rename changes the app's
/// slug, so a scope built from a pre-rename snapshot does not match this.
async fn current_prefix(pool: &sqlx::SqlitePool, scope: &Scope) -> anyhow::Result<Option<String>> {
    let Some(app) = db::get_app(pool, scope.app_id()).await? else {
        return Ok(None);
    };
    Ok(Some(match scope {
        Scope::App { .. } => format!("fleets/{}/", app.slug),
        Scope::Environment { env_id, .. } => match db::get_environment(pool, env_id).await? {
            Some(env) if env.app_id == app.id => format!("envs/{}/{}/", env.app_slug, env.label),
            _ => return Ok(None),
        },
    }))
}

/// The scope's live key, minting one when it has none that fits.
async fn ensure(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    provider: &dyn CredentialProvider,
    scope: &Scope,
) -> anyhow::Result<AppCredentials> {
    let scope_key = scope.key();
    let prefix = scope.prefix();
    let store = store_id(cfg, provider);
    let _guard = db::mutate_fence().await;
    // The app delete removes its row under this same lock: a mint for an app
    // that is being deleted must not start at all. A mint already in flight
    // completed before the delete's transaction, which marks its row
    // `revoking`; see `db::delete_app`.
    //
    // The scope is what the caller *asked* for, and a fleet spawn builds it
    // from its app snapshot before requesting credentials: after a slug rename
    // that snapshot names a prefix the app no longer owns. The app id still
    // exists, so the existence check alone would hand that spawn (or mint) a
    // key for the old slug — which another app can have taken by now, giving
    // the old app a key to the new owner's objects. Compare against the rows
    // as they are now, under the same fence the rename's row write takes.
    match current_prefix(pool, scope).await? {
        Some(current) if current == prefix => {}
        Some(current) => anyhow::bail!(
            "scope {scope_key} names {prefix}, but app {} now lives under {current}; no scoped key is minted for a prefix it no longer owns",
            scope.app_id()
        ),
        None => anyhow::bail!(
            "app {} no longer exists; no scoped key is minted for {prefix}",
            scope.app_id()
        ),
    }
    if let Some(row) = db::live_scoped_credential(pool, &scope_key).await? {
        if row.prefix == prefix && row.store == store {
            let master = cfg.require_master_key()?;
            match decrypt(master, SCOPED_CTX, &scope_key, &row.nonce, &row.ciphertext)
                .and_then(|json| Ok(serde_json::from_str::<StoredKey>(&json)?))
            {
                Ok(key) => {
                    // The durable owner check doubles as the lease refresh:
                    // a retry adopting an old row is no longer stale.
                    db::touch_scoped_credential(pool, &scope_key).await?;
                    return Ok(AppCredentials {
                        access_key: key.access_key,
                        secret_key: key.secret_key,
                        session_token: key.session_token,
                    });
                }
                // Never silently re-seal: a row that does not open under the
                // loaded master key (KEK change, or a pre-migration row)
                // fails the call so the operator runs the explicit
                // `reissue_undecryptable` path. The handle stays plaintext,
                // so the old key remains revocable.
                Err(_) => {
                    return Err(CredentialError::NeedsReissue {
                        scope: scope_key.clone(),
                    }
                    .into())
                }
            }
        }
        // Moved prefix (rename) or another store: supersede.
        db::mark_scoped_credential_revoking(pool, &row.handle).await?;
    }
    // A key that still reaches this prefix must be gone before a new owner
    // gets the prefix: a slug or label reused after a delete would otherwise
    // share its data with whoever kept the old key. Two shapes count:
    // - a row already `revoking` (a teardown started, its store delete not
    //   landed yet);
    // - a still-`live` row whose app row no longer exists — a delete that died
    //   before its atomic mark, or a database from before that mark. The
    //   periodic sweep only reads `revoking` rows, so this shape would
    //   otherwise keep a valid key on the prefix forever.
    for row in db::scoped_credentials_for_prefix(pool, &prefix).await? {
        if row.store != store {
            continue;
        }
        // A `live` row is stale when its app is gone *or* when the app no
        // longer names this prefix: a rename commits the row update and only
        // then marks the old keys, so a crash (or a failed mark) in between
        // leaves the old key reaching a prefix a different app now owns.
        let stale = match row.state {
            db::ScopedCredentialState::Revoking => true,
            db::ScopedCredentialState::Live => !live_row_owns_prefix(pool, &row).await?,
        };
        if !stale {
            continue;
        }
        if row.state == db::ScopedCredentialState::Live {
            // Stop handing it out before the store call: a crash between the
            // two must leave a row the sweep retries, never a live key.
            db::mark_scoped_credential_revoking(pool, &row.handle).await?;
        }
        revoke_row(pool, provider, &row).await.map_err(|e| {
            anyhow::anyhow!(
                "a previous key for {prefix} is not revoked yet, so no new key is minted: {e:#}"
            )
        })?;
    }
    let minted = provider
        .mint(&cfg.s3_bucket, &prefix)
        .await
        .map_err(|e| anyhow::anyhow!("mint scoped bucket key for {prefix}: {e:#}"))?;
    // The write path never stores root keys: a provider that handed them back
    // would silently undo the isolation this exists for.
    if minted.access_key == cfg.aws_access_key_id {
        let _ = provider.revoke(&minted.handle).await;
        anyhow::bail!(
            "{} returned the root access key for {prefix}",
            provider.name()
        );
    }
    let json = serde_json::to_string(&StoredKey {
        access_key: minted.access_key.clone(),
        secret_key: minted.secret_key.clone(),
        session_token: minted.session_token.clone(),
    })?;
    let (nonce, ciphertext) = encrypt(cfg.require_master_key()?, SCOPED_CTX, &scope_key, &json)?;
    let row = db::NewScopedCredential {
        app_id: scope.app_id(),
        ciphertext: &ciphertext,
        handle: &minted.handle,
        nonce: &nonce,
        prefix: &prefix,
        scope: &scope_key,
        store: &store,
    };
    if let Err(e) = db::insert_scoped_credential(pool, &row).await {
        // Unrecorded, the key could never be revoked: delete it now.
        if let Err(revoke) = provider.revoke(&minted.handle).await {
            tracing::error!(
                handle = %minted.handle,
                prefix = %prefix,
                error = %format!("{revoke:#}"),
                "minted a scoped key that could not be stored or revoked; delete it at the store"
            );
        }
        return Err(e.into());
    }
    tracing::info!(scope = %scope_key, prefix = %prefix, provider = provider.name(), "minted scoped bucket key");
    Ok(AppCredentials {
        access_key: minted.access_key,
        secret_key: minted.secret_key,
        session_token: minted.session_token,
    })
}

/// Whether a `live` credential row still reaches the prefix its scope names
/// today. `false` when the owning app (or environment) row is gone, or when
/// that scope now lives under another prefix — a rename whose key mark never
/// ran. [`ensure`] revokes such a row before it mints for the reused prefix.
async fn live_row_owns_prefix(
    pool: &sqlx::SqlitePool,
    row: &db::ScopedCredential,
) -> anyhow::Result<bool> {
    let Some(app) = db::get_app(pool, &row.app_id).await? else {
        return Ok(false);
    };
    let expected = match row.scope.strip_prefix("env:") {
        Some(env_id) => match db::get_environment(pool, env_id).await? {
            Some(env) => format!("envs/{}/{}/", env.app_slug, env.label),
            None => return Ok(false),
        },
        // `app:<id>` and anything else this table holds name the app scope.
        None => format!("fleets/{}/", app.slug),
    };
    Ok(expected == row.prefix)
}

#[derive(serde::Deserialize, serde::Serialize)]
struct StoredKey {
    access_key: String,
    secret_key: String,
    /// R2 temporary credentials only; old rows (all IAM) have none.
    #[serde(default)]
    session_token: Option<String>,
}

async fn revoke_row(
    pool: &sqlx::SqlitePool,
    provider: &dyn CredentialProvider,
    row: &db::ScopedCredential,
) -> anyhow::Result<()> {
    provider.revoke(&row.handle).await?;
    db::delete_scoped_credential(pool, &row.handle).await?;
    tracing::info!(scope = %row.scope, app_id = %row.app_id, prefix = %row.prefix, "revoked scoped bucket key");
    Ok(())
}

/// Revoke every key of one app: its own and its environments'. Delete and
/// rename (whose prefixes moved) call it; the next spawn mints fresh keys.
/// The rows are marked first, so nothing hands the keys out again even when
/// the store refuses the delete; [`sweep`] retries those.
pub async fn revoke_app(pool: &sqlx::SqlitePool, cfg: &Config, app_id: &str) -> anyhow::Result<()> {
    db::mark_app_scoped_credentials_revoking(pool, app_id).await?;
    sweep(pool, cfg).await;
    Ok(())
}

/// Remove one environment: mark its live key `revoking` and drop its row as
/// one step under the mint fence ([`ensure`] holds the same fence from its
/// prefix check through the key insert). A mint that already passed its check
/// either lands first — and this marks the key it inserted — or, seeing the
/// row gone, refuses. Without the fence a mint could insert a live key after
/// the row was deleted, which nothing would ever mark again (the boot
/// reconcile has already run and the sweep reads only `revoking` rows). The
/// store delete is the periodic [`sweep`]'s job, run here after the row is
/// gone.
pub async fn delete_environment(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    env_id: &str,
) -> anyhow::Result<()> {
    {
        let _guard = db::mutate_fence().await;
        if let Some(row) = db::live_scoped_credential(pool, &format!("env:{env_id}")).await? {
            db::mark_scoped_credential_revoking(pool, &row.handle).await?;
        }
        db::delete_environment_row(pool, env_id).await?;
    }
    sweep(pool, cfg).await;
    Ok(())
}

/// Rows the boot reconcile cleaned up.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OrphanRows {
    /// Scoped keys newly marked `revoking` (their store delete is pending).
    pub keys_marked: usize,
    /// Operator-token rows dropped.
    pub tokens_dropped: usize,
    /// Rows the pass could not mark/drop. One bad row never stops the others;
    /// a later pass (or the next boot) retries these.
    pub failed: usize,
}

impl OrphanRows {
    pub fn nothing(&self) -> bool {
        self.keys_marked == 0 && self.tokens_dropped == 0 && self.failed == 0
    }
}

/// Boot reconcile of credential rows whose app row is gone.
///
/// A delete marks its scoped keys `revoking` in the row-delete transaction, but
/// a database written by an older build (or a row orphaned by any other path)
/// can still hold a `live` key for an app that no longer exists — and the same
/// goes for `fleet_operator_token` rows. Nothing would ever look at a live one
/// again: [`sweep`] reads only `revoking` rows, and the orphan *store* pass
/// protects any handle a row still names. Marking/dropping them here lets the
/// periodic sweep revoke the store side, so a re-created slug can never be
/// handed a key or token minted for its predecessor.
///
/// Local-only (no store call) and non-fatal: boot logs a failure and leaves the
/// rows for the next boot; the loop's first tick runs [`sweep`].
pub async fn reconcile_orphans(pool: &sqlx::SqlitePool) -> anyhow::Result<OrphanRows> {
    // Same fence as `sweep`/`ensure`: a mint that commits a row while this
    // reads must be serialized with the read-and-mark, so the pass can never
    // mark a key that a concurrent ensure just minted for a live app (and the
    // token cache eviction is only consistent with its row under this lock).
    let _guard = db::mutate_fence().await;
    let mut report = OrphanRows::default();
    for row in db::orphan_scoped_credentials(pool).await? {
        if row.state != db::ScopedCredentialState::Live {
            continue;
        }
        // Per-row failures are counted, never fatal to the pass: one bad row
        // (a transient lock, a foreign key) must not keep every other orphan
        // key reachable.
        match db::mark_scoped_credential_revoking(pool, &row.handle).await {
            Ok(()) => {
                report.keys_marked += 1;
                tracing::info!(
                    scope = %row.scope,
                    app_id = %row.app_id,
                    "marked an orphaned scoped key for revocation"
                );
            }
            Err(e) => {
                report.failed += 1;
                tracing::warn!(
                    scope = %row.scope,
                    app_id = %row.app_id,
                    error = %e,
                    "could not mark an orphaned scoped key; a later pass retries it"
                );
            }
        }
    }
    for scope in db::orphan_operator_token_scopes(pool).await? {
        match db::remove_operator_token_row(pool, &scope).await {
            Ok(()) => {
                forget_operator_token(&scope);
                report.tokens_dropped += 1;
                tracing::info!(scope = %scope, "dropped an orphaned operator token");
            }
            Err(e) => {
                report.failed += 1;
                tracing::warn!(
                    scope = %scope,
                    error = %e,
                    "could not drop an orphaned operator token; a later pass retries it"
                );
            }
        }
    }
    Ok(report)
}

/// Cello's operator-token variable: set on every fleet node, and sent back
/// on every runner-to-Cello internal call — the Bearer header for HTTP, the
/// env for the in-tree CLIs that read it themselves. Probes use the public
/// health endpoint, which the token does not guard.
pub const OPERATOR_TOKEN_ENV: &str = "CELLO_OPERATOR_TOKEN";

/// Mint a fresh operator token: 32 random bytes, base64url. Cello refuses
/// to boot on an empty value or one with surrounding whitespace, and this
/// spelling carries neither. Never logged: callers keep it in process env
/// and request headers only.
pub fn mint_operator_token() -> String {
    use base64::Engine as _;
    use rand::TryRng as _;
    let mut bytes = [0u8; 32];
    rand::rngs::SysRng
        .try_fill_bytes(&mut bytes)
        .expect("os randomness");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Tokens this process ensured, by scope key: fleet spawn populates it (it
/// holds the pool), and the runner-to-cello callers that run without one —
/// the reload POST, the DO probe, the cello CLI env — read from it. A miss
/// means this runner never spawned the fleet, so no live node of ours can
/// expect the token; those callers then proceed without it and fail safe (a
/// 401 reads as unreachable, exactly as a dead fleet does).
static OPERATOR_TOKENS: std::sync::LazyLock<RwLock<HashMap<String, String>>> =
    std::sync::LazyLock::new(|| RwLock::new(HashMap::new()));

/// The cached token for `scope_key`, if this process ensured that fleet.
pub fn cached_operator_token(scope_key: &str) -> Option<String> {
    OPERATOR_TOKENS
        .read()
        .ok()
        .and_then(|tokens| tokens.get(scope_key).cloned())
}

#[cfg(test)]
pub(crate) fn cache_operator_token_for_test(scope_key: &str, token: &str) {
    cache_operator_token(scope_key, token);
}

fn cache_operator_token(scope_key: &str, token: &str) {
    if let Ok(mut tokens) = OPERATOR_TOKENS.write() {
        tokens.insert(scope_key.to_string(), token.to_string());
    }
}

/// Evict one scope's token: the cache is a second copy of the row, so it has
/// to die with the row or a deleted/recreated slug could be probed with the
/// dead token until the process restarts.
fn forget_operator_token(scope_key: &str) {
    if let Ok(mut tokens) = OPERATOR_TOKENS.write() {
        tokens.remove(scope_key);
    }
}

/// Drop one fleet's stored operator token *and* its cached copy. This is the
/// only way the row is deleted: [`db::remove_operator_token_row`] alone would
/// leave the cache pointing at a token no row backs. Holds the mint fence so a
/// concurrent [`operator_token`] cannot mint and cache between the row delete
/// and the eviction.
pub async fn delete_operator_token(pool: &sqlx::SqlitePool, scope_key: &str) -> sqlx::Result<()> {
    let _guard = db::mutate_fence().await;
    db::remove_operator_token_row(pool, scope_key).await?;
    forget_operator_token(scope_key);
    Ok(())
}

/// Drop every operator token of one app and its environments, evicting each
/// scope's cached copy (app delete; a recreated slug mints fresh tokens).
/// Holds the mint fence across the scope read and the delete for the same reason:
/// a token minted in that window would otherwise stay cached for a row this
/// delete removes.
pub async fn delete_app_operator_tokens(pool: &sqlx::SqlitePool, app_id: &str) -> sqlx::Result<()> {
    let _guard = db::mutate_fence().await;
    let scopes = db::operator_token_scopes_for_app(pool, app_id).await?;
    db::remove_app_operator_token_rows(pool, app_id).await?;
    for scope in scopes {
        forget_operator_token(&scope);
    }
    Ok(())
}

/// Associated data for an operator token row: the scope, namespaced away
/// from the scoped-credential table (same KEK, same scope strings) so a row
/// transplanted across tables does not decrypt either.
fn operator_token_aad(scope_key: &str) -> String {
    format!("op:{scope_key}")
}

/// This fleet's cello operator token, minting and storing it on first use:
/// 32 random bytes per scope, sealed under the instance-master-key subkey
/// for the token table with the namespaced scope as associated data — the
/// same envelope as [`ensure`], so the bucket snapshot is not a token dump
/// and a row copied onto another scope (or across tables) does not decrypt.
/// Stable across restarts (the row is re-read); app and environment deletes
/// drop the row, so a recreated slug mints fresh. A row that no longer
/// decrypts fails with [`CredentialError::NeedsReissue`] instead of
/// replacing itself: the running fleet keeps serving on the old token until
/// the operator runs [`reissue_undecryptable`] and the next spawn adopts it.
pub async fn operator_token(
    pool: &sqlx::SqlitePool,
    master: &MasterKey,
    scope_key: &str,
    app_id: &str,
) -> anyhow::Result<String> {
    if let Some(token) = cached_operator_token(scope_key) {
        return Ok(token);
    }
    let _guard = db::mutate_fence().await;
    if let Some(token) = cached_operator_token(scope_key) {
        return Ok(token);
    }
    let token = ensure_operator_token_row(pool, master, scope_key, app_id).await?;
    cache_operator_token(scope_key, &token);
    Ok(token)
}

/// The row behind [`operator_token`], without the cache: re-read a live
/// row, or mint and store. Split out so tests can drive reissue past the
/// same-process cache (a restarted runner always reads the row).
async fn ensure_operator_token_row(
    pool: &sqlx::SqlitePool,
    master: &MasterKey,
    scope_key: &str,
    app_id: &str,
) -> anyhow::Result<String> {
    let aad = operator_token_aad(scope_key);
    if let Some((nonce, ciphertext)) = db::get_operator_token(pool, scope_key).await? {
        match decrypt(master, OPERATOR_CTX, &aad, &nonce, &ciphertext) {
            Ok(token) => return Ok(token),
            // Never silently re-seal: see the `ensure` branch above.
            Err(_) => {
                return Err(CredentialError::NeedsReissue {
                    scope: scope_key.to_string(),
                }
                .into())
            }
        }
    }
    let token = mint_operator_token();
    let (nonce, ciphertext) = encrypt(master, OPERATOR_CTX, &aad, &token)?;
    // A superseded row (undecryptable after a rotation) goes before the
    // insert: the scope is the primary key, and two rows cannot share it.
    db::remove_operator_token_row(pool, scope_key).await?;
    db::insert_operator_token(pool, scope_key, app_id, &nonce, &ciphertext).await?;
    tracing::info!(scope = %scope_key, "minted cello operator token");
    Ok(token)
}

/// What one explicit reissue pass did. Returned (not just logged) so the
/// operator — and tests — see the outcome without reading process state.
// REMAINDER (Authority): consumed by the operator reissue command (admin
// socket / CLI), which is parent-owned; until then this is exercised by
// tests, not by a running install.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReissueReport {
    /// Sealed scoped rows that no longer opened, now marked `revoking` (the
    /// periodic [`sweep`] retracts them at the store by their plaintext
    /// handle; the next [`ensure`] mints fresh).
    pub scoped_marked_revoking: usize,
    /// Operator-token rows that no longer opened, now dropped (the next
    /// [`operator_token`] call mints fresh; the cache is evicted here).
    pub operator_tokens_dropped: usize,
}

/// Explicit operator reissue path for sealed rows that no longer open under
/// the loaded instance master key (a KEK change, or rows sealed before the
/// master-key migration). This is the ONLY migration: nothing here mints or
/// re-seals — it only revokes the old material by its plaintext handle
/// (scoped keys, via the `revoking` mark the [`sweep`] retires) or drops it
/// (operator tokens), so the next normal call mints fresh under the current
/// key. Rows that still open are left untouched.
// REMAINDER (Authority): see [`ReissueReport`].
#[allow(dead_code)]
pub async fn reissue_undecryptable(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
) -> anyhow::Result<ReissueReport> {
    let master = cfg.require_master_key()?;
    let _guard = db::mutate_fence().await;
    let mut report = ReissueReport::default();
    for row in db::live_scoped_credentials(pool).await? {
        if decrypt(master, SCOPED_CTX, &row.scope, &row.nonce, &row.ciphertext).is_err() {
            db::mark_scoped_credential_revoking(pool, &row.handle).await?;
            tracing::warn!(scope = %row.scope, handle = %row.handle, "reissued undecryptable scoped row: marked revoking");
            report.scoped_marked_revoking += 1;
        }
    }
    for (scope, _app_id, nonce, ciphertext) in db::all_operator_tokens(pool).await? {
        let aad = operator_token_aad(&scope);
        if decrypt(master, OPERATOR_CTX, &aad, &nonce, &ciphertext).is_err() {
            db::remove_operator_token_row(pool, &scope).await?;
            forget_operator_token(&scope);
            tracing::warn!(scope = %scope, "reissued undecryptable operator token: dropped row");
            report.operator_tokens_dropped += 1;
        }
    }
    Ok(report)
}

/// A live transfer scratch key older than this has no running import: the
/// import deadline is capped at 55 minutes and the stale-claim lease at one
/// hour. Marking it here lets the same sweep delete it after a crash.
const TRANSFER_SCRATCH_LEASE_SECS: i64 = 3600;

/// Claim stale transfer scopes and run their bounded operator cleanup outside
/// the global mutation fence. The durable cleanup row is the ownership token:
/// reuse refuses while it exists, so an operator reap cannot race a retry.
async fn claim_stale_transfer_cleanups(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
) -> Vec<db::ScopedCredential> {
    // Expired markers are residue from a crash; drop them while the mutation
    // fence is held. A live cleanup is bounded well inside the lease.
    if let Err(error) = db::reap_stale_transfer_cleanups(pool).await {
        tracing::warn!(error = %error, "reap expired transfer cleanup markers");
    }
    if cfg.transfer_scratch.is_none() {
        return Vec::new();
    }
    if !matches!(&cfg.credentials, Credentials::Scoped(_)) {
        return Vec::new();
    }
    let rows = match db::stale_live_transfer_credentials(pool, TRANSFER_SCRATCH_LEASE_SECS).await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(error = %error, "list stale transfer scratch keys");
            return Vec::new();
        }
    };
    let mut claimed = Vec::new();
    for row in rows {
        match transfer_scratch_identity(cfg, &row) {
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    scope = %row.scope,
                    stored_prefix = %row.prefix,
                    stored_store = %row.store,
                    error = %error,
                    "stale transfer scratch row does not match today's exact identity; keeping the key"
                );
                continue;
            }
        }
        match db::claim_transfer_cleanup(pool, &row.scope).await {
            Ok(true) => claimed.push(row),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(error = %error, scope = %row.scope, "claim transfer cleanup")
            }
        }
    }
    claimed
}

/// Run one bounded cleanup and only revoke after the exact owned scratch
/// prefix/work dir is confirmed empty. Failure releases the ownership token so
/// a later sweep retries, and keeps the live credential row.
async fn settle_transfer_cleanup(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    row: &db::ScopedCredential,
) {
    let Some(scratch_cfg) = cfg.transfer_scratch.as_ref() else {
        return;
    };
    let Credentials::Scoped(provider) = &cfg.credentials else {
        return;
    };
    // Re-check the exact identity after claiming: a config reload between
    // listing and this bounded reap must not redirect it to a new prefix or
    // store. A mismatch keeps the live/revoking row and releases the marker.
    let identity = match transfer_scratch_identity(cfg, row) {
        Ok(identity) => identity,
        Err(error) => {
            tracing::warn!(
                scope = %row.scope,
                error = %error,
                "transfer scratch identity changed before cleanup; keeping the key"
            );
            let _ = db::release_transfer_cleanup(pool, &row.scope).await;
            return;
        }
    };
    let operation_id = identity.operation_id.as_str();
    let scratch = crate::host::transfer_d1::ScratchGrant {
        store: crate::host::transfer::Store::new(
            scratch_cfg.endpoint.clone(),
            scratch_cfg.bucket.clone(),
            scratch_cfg.region.clone(),
        ),
        keys: crate::host::transfer::Keys::runner(cfg),
        prefix: scratch_cfg.prefix.clone(),
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        crate::host::transfer_d1::reap_persisted_obligation(
            operation_id,
            &scratch,
            &crate::host::exec::work_root(cfg),
        ),
    )
    .await;
    let cleaned = matches!(result, Ok(Ok(())));
    if cleaned {
        let marked =
            db::mark_transfer_revoking_if_stale(pool, &row.scope, TRANSFER_SCRATCH_LEASE_SECS)
                .await
                .unwrap_or(false);
        if marked {
            if let Err(error) = revoke_row(pool, provider.as_ref(), row).await {
                tracing::warn!(
                    scope = %row.scope,
                    error = %format!("{error:#}"),
                    "revoked cleaned transfer scratch key failed; retrying"
                );
            }
        } else {
            tracing::warn!(
                scope = %row.scope,
                "cleaned transfer scratch row was no longer stale; keeping it"
            );
        }
    } else {
        match result {
            Ok(Err(error)) => tracing::warn!(
                error = %error,
                scope = %row.scope,
                "transfer scratch cleanup not confirmed; keeping the live key"
            ),
            Err(_) => tracing::warn!(
                scope = %row.scope,
                "transfer scratch cleanup timed out; keeping the live key"
            ),
            Ok(Ok(())) => {}
        }
    }
    let _ = db::release_transfer_cleanup(pool, &row.scope).await;
}

/// Delete every key marked `revoking` at the store. A failure stays marked
/// and is retried on the next pass. Returns how many are still pending.
pub async fn sweep(pool: &sqlx::SqlitePool, cfg: &Config) -> usize {
    // The mutation fence only protects the short durable ownership claim;
    // bounded network cleanup runs after it is released so an unrelated mint
    // or revoke is never blocked by a scratch store.
    let claimed = {
        let _guard = db::mutate_fence().await;
        claim_stale_transfer_cleanups(pool, cfg).await
    };
    for row in claimed {
        settle_transfer_cleanup(pool, cfg, &row).await;
    }
    let pending = match db::revoking_scoped_credentials(pool).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "list pending key revocations");
            return 0;
        }
    };
    if pending.is_empty() {
        return 0;
    }
    let Credentials::Scoped(provider) = &cfg.credentials else {
        tracing::warn!(
            pending = pending.len(),
            mode = %cfg.credentials.summary(),
            "scoped keys are awaiting revocation but no provider is configured to delete them"
        );
        return pending.len();
    };
    let tenant_store = store_id(cfg, provider.as_ref());
    let mut left = 0;
    for row in pending {
        if row.scope.starts_with("transfer:") {
            // A one-operation scratch key is routed by its durable exact
            // identity, never the fleet identity. A changed prefix, endpoint,
            // bucket or provider keeps the row/obligation: dropping it would
            // strand the tenant's copied D1 bytes without a key.
            if let Err(error) = transfer_scratch_identity(cfg, &row) {
                left += 1;
                tracing::warn!(
                    handle = %row.handle,
                    stored_prefix = %row.prefix,
                    store = %row.store,
                    error = %error,
                    "transfer scratch identity no longer matches; keeping the revoking row"
                );
                continue;
            }
        } else if row.store != tenant_store {
            // Minted in a store this runner no longer administers for tenant
            // keys: nothing here can delete it, and keeping the row would
            // retry forever.
            tracing::warn!(
                handle = %row.handle,
                store = %row.store,
                state = row.state.as_str(),
                "dropping a scoped key minted in another store; delete it there by hand"
            );
            if let Err(e) = db::delete_scoped_credential(pool, &row.handle).await {
                tracing::warn!(error = %e, "drop foreign scoped key row");
            }
            continue;
        }
        if let Err(e) = revoke_row(pool, provider.as_ref(), &row).await {
            left += 1;
            tracing::warn!(
                scope = %row.scope,
                prefix = %row.prefix,
                error = %format!("{e:#}"),
                "scoped key revocation failed; retrying on the next sweep"
            );
        }
    }
    left
}

/// What one orphan pass found. Returned (not just logged) so tests assert
/// the outcome without reading process-global status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrphanSweepReport {
    /// Principals the store listed as managed by this runner.
    pub listed: usize,
    /// Of those, revoked because no `scoped_credential` row names them.
    pub revoked: usize,
    /// The listing (or DB read) failure, when the store could not be read.
    /// Set means nothing was revoked.
    pub error: Option<String>,
}

/// Last orphan-pass outcome for `/ready` and `make doctor`.
#[derive(Clone, Debug)]
struct OrphanSweepStatus {
    last_run: Option<std::time::SystemTime>,
    revoked_total: u64,
    last_error: Option<String>,
    install_tag: Option<String>,
}

static ORPHAN_SWEEP_STATUS: std::sync::Mutex<OrphanSweepStatus> =
    std::sync::Mutex::new(OrphanSweepStatus {
        last_run: None,
        revoked_total: 0,
        last_error: None,
        install_tag: None,
    });

/// `/ready` shows the error, which echoes store status text: bound its
/// length so one hostile or verbose store reply cannot bloat the status.
const MAX_SWEEP_ERROR_LEN: usize = 300;

fn truncate_sweep_error(raw: &str) -> String {
    if raw.len() <= MAX_SWEEP_ERROR_LEN {
        return raw.to_string();
    }
    let mut end = MAX_SWEEP_ERROR_LEN;
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &raw[..end])
}

fn note_orphan_sweep(report: &OrphanSweepReport, install_tag: Option<&str>) {
    if let Ok(mut status) = ORPHAN_SWEEP_STATUS.lock() {
        status.last_run = Some(std::time::SystemTime::now());
        status.revoked_total += report.revoked as u64;
        status.last_error = report.error.clone().map(|e| truncate_sweep_error(&e));
        if let Some(tag) = install_tag {
            status.install_tag = Some(tag.to_string());
        }
    }
}

/// Additive `/ready` surface for the orphan pass: the install tag (absent
/// before the first scoped pass), seconds since the last run (absent before
/// the first), total orphans revoked, and the last listing error, if any.
pub fn orphan_sweep_status() -> serde_json::Value {
    let (ago, total, error, tag) = match ORPHAN_SWEEP_STATUS.lock() {
        Ok(status) => (
            status
                .last_run
                .and_then(|at| at.elapsed().ok())
                .map(|age| age.as_secs()),
            status.revoked_total,
            status.last_error.clone(),
            status.install_tag.clone(),
        ),
        Err(_) => (None, 0, None, None),
    };
    serde_json::json!({
        "install_tag": tag,
        "last_secs_ago": ago,
        "revoked_total": total,
        "last_error": error,
    })
}

/// The orphan pass runs at boot (no pass yet) and then every `interval`.
/// `now` is a parameter so tests inject the clock instead of sleeping.
pub fn orphan_sweep_due(
    last: Option<std::time::Instant>,
    now: std::time::Instant,
    interval: std::time::Duration,
) -> bool {
    last.is_none_or(|at| now.saturating_duration_since(at) >= interval)
}

/// Reconcile the store against the DB: revoke every managed principal with
/// no `scoped_credential` row (live or revoking) — the orphans a crash in
/// the snapshot loss window (or any DB loss) leaves behind, which [`sweep`]
/// can never see because it only acts on rows.
///
/// Safety, in order:
/// - the store listing runs without the mint fence: holding it across
///   network I/O would stall every fleet spawn and deploy for the whole
///   pass. Each candidate is fenced instead — take the fence, re-check that
///   no row names it, revoke that one key, release — so a key being minted
///   (no row committed yet) can never be judged orphaned: an in-flight mint
///   holds the fence until its row commits, so waiting for it is the
///   fence;
/// - revokes only install-bound principals the listing returns (tag in the
///   IAM path and name on AWS, in the attached policy on MinIO/RustFS),
///   never foreign principals or the operator's keys;
/// - a listing or bulk DB failure revokes nothing and records the error for
///   `/ready` and `make doctor` (fail-safe); a per-key row re-check failure
///   skips that key for this pass (leak, retried next pass — never a
///   wrong revoke).
///
/// Rows minted in another store keep [`sweep`]'s handling: any row, in any
/// store, protects its handle.
///
/// Assumes one runner owns the DB (see `db::mutate_fence`): it is per-process.
pub async fn orphan_sweep(pool: &sqlx::SqlitePool, cfg: &Config) -> OrphanSweepReport {
    let Credentials::Scoped(provider) = &cfg.credentials else {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                mode = %cfg.credentials.summary(),
                "no orphan credential sweep: only scoped stores list their principals"
            );
        }
        let report = OrphanSweepReport::default();
        note_orphan_sweep(&report, None);
        return report;
    };
    let install_tag = provider.install_tag().to_string();
    let listed = match provider.list_managed().await {
        Ok(handles) => handles,
        Err(e) => {
            let report = OrphanSweepReport {
                listed: 0,
                revoked: 0,
                error: Some(format!("{e:#}")),
            };
            tracing::warn!(
                error = %format!("{e:#}"),
                "orphan credential listing failed; revoking nothing"
            );
            note_orphan_sweep(&report, Some(&install_tag));
            return report;
        }
    };
    let known = match db::all_scoped_credential_handles(pool).await {
        Ok(handles) => handles,
        Err(e) => {
            let report = OrphanSweepReport {
                listed: listed.len(),
                revoked: 0,
                error: Some(format!("{e:#}")),
            };
            tracing::warn!(
                error = %format!("{e:#}"),
                "orphan credential sweep could not read its rows; revoking nothing"
            );
            note_orphan_sweep(&report, Some(&install_tag));
            return report;
        }
    };
    let known: std::collections::HashSet<&str> = known.iter().map(String::as_str).collect();
    let mut revoked = 0;
    for handle in &listed {
        if !provider.manages(handle) || known.contains(handle.as_str()) {
            continue;
        }
        let _guard = db::mutate_fence().await;
        match db::scoped_credential_handle_exists(pool, handle).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    handle = %handle,
                    error = %e,
                    "orphan sweep could not re-check the row; skipping this key"
                );
                continue;
            }
        }
        match provider.revoke(handle).await {
            Ok(()) => {
                revoked += 1;
                tracing::info!(handle = %handle, "revoked orphan scoped bucket key");
            }
            Err(e) => {
                tracing::warn!(
                    handle = %handle,
                    error = %format!("{e:#}"),
                    "orphan key revocation failed; retrying on the next sweep"
                );
            }
        }
    }
    let report = OrphanSweepReport {
        listed: listed.len(),
        revoked,
        error: None,
    };
    note_orphan_sweep(&report, Some(&install_tag));
    report
}

/// SigV4-sign one store request, as one struct instead of eleven
/// parameters. Shared by the MinIO admin API (service `s3`) and the AWS IAM
/// API (service `iam`): both take the canonical
/// `METHOD\nuri\nsorted-query\nheaders\nsigned-headers\npayload-hash` form
/// over the same HMAC chain.
pub struct SigV4<'a> {
    pub method: &'a str,
    pub uri: &'a str,
    pub query: &'a str,
    pub host: &'a str,
    pub region: &'a str,
    pub service: &'a str,
    pub access_key: &'a str,
    pub secret_key: &'a str,
    pub payload_hash: &'a str,
    pub amz_date: &'a str,
    pub date_stamp: &'a str,
}

impl SigV4<'_> {
    pub fn authorization(&self) -> String {
        use hmac::{Hmac, KeyInit, Mac};
        use sha2::{Digest, Sha256};
        let mut parts: Vec<&str> = self.query.split('&').filter(|p| !p.is_empty()).collect();
        parts.sort_unstable();
        let canonical = format!(
            "{}\n{}\n{}\nhost:{}\nx-amz-date:{}\n\nhost;x-amz-date\n{}",
            self.method,
            self.uri,
            parts.join("&"),
            self.host,
            self.amz_date,
            self.payload_hash
        );
        let scope = format!(
            "{}/{}/{}/aws4_request",
            self.date_stamp, self.region, self.service
        );
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{}\n{}\n{}",
            self.amz_date,
            scope,
            hex_encode(Sha256::digest(canonical.as_bytes()).as_slice())
        );
        let mac = |key: &[u8], msg: &str| {
            let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("hmac key");
            Mac::update(&mut m, msg.as_bytes());
            Mac::finalize(m).into_bytes().to_vec()
        };
        let mut key = mac(
            format!("AWS4{}", self.secret_key).as_bytes(),
            self.date_stamp,
        );
        for s in [self.region, self.service, "aws4_request"] {
            key = mac(&key, s);
        }
        let signature = hex_encode(&mac(&key, &to_sign));
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders=host;x-amz-date, Signature={signature}",
            self.access_key, scope
        )
    }
}

/// Hex digests without a new dependency.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 15) as usize] as char);
    }
    out
}

/// Current UTC time formatted for SigV4 (`amz_date`, `date_stamp`).
pub fn sigv4_now() -> (String, String) {
    let now = chrono::Utc::now();
    (
        now.format("%Y%m%dT%H%M%SZ").to_string(),
        now.format("%Y%m%d").to_string(),
    )
}

/// Random alphanumeric string for generated access/secret keys (MinIO wants
/// 8–40 chars; keys start with a letter so no store mistakes one for a
/// number).
pub fn random_key(len: usize) -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut bytes = vec![0u8; len];
    use rand::TryRng;
    rand::rngs::SysRng
        .try_fill_bytes(&mut bytes)
        .expect("os randomness");
    let mut out = String::with_capacity(len);
    out.push((b'a' + bytes[0] % 26) as char);
    for b in &bytes[1..] {
        out.push(CHARSET[(b % 62) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests;
