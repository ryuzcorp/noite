//! Native S3 client (T2.1): rusty-s3 signs requests, one pooled reqwest client
//! sends them. No Python interpreter per call; streaming bodies for bundles
//! and snapshots. The `s3_*` helpers keep their signatures so call sites don't
//! change; listings keep the aws CLI's JSON shape for the same reason.

use anyhow::{bail, Context};
use std::future::Future;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use instant_xml::FromXml;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};

use crate::config::Config;
use crate::host::exec::work_root;

/// True when an S3 error means "the object does not exist", as opposed
/// to the store being unreachable. Callers that treat "missing" as "start
/// fresh" must not do so on a transport error, or they overwrite good state.
///
/// Classification never scans free text: the target key rides inside every
/// message, so a `"NoSuchKey"`/`"NotFound"` substring match reads a 5xx or a
/// transport failure on a key named `NotFound...` as "missing". Instead
/// [`s3_err_msg`] attaches an [`S3NotFound`] marker when the body carries
/// the store's `<Code>NoSuchKey</Code>`, and this matches that marker by
/// downcast. A `<Code>NoSuchBucket</Code>` body is a configuration error
/// (wrong bucket), never "missing": reading it as absent would start fresh
/// and upload an empty database over the good snapshot.
pub fn is_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<S3NotFound>().is_some()
}

/// Marker for "the store answered `<Code>NoSuchKey</Code>` for the object":
/// the key is absent, not the store unreachable. Attached at construction by
/// [`s3_err_msg`], matched by [`is_not_found`] through the anyhow chain.
/// Never attached for `<Code>NoSuchBucket</Code>`, which is a wrong-bucket
/// configuration error even when its status is 404.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct S3NotFound;

impl std::fmt::Display for S3NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "object not found")
    }
}

impl std::error::Error for S3NotFound {}

pub fn aws_env(cfg: &Config) -> Vec<(&'static str, String)> {
    vec![
        ("AWS_ACCESS_KEY_ID", cfg.aws_access_key_id.clone()),
        ("AWS_SECRET_ACCESS_KEY", cfg.aws_secret_access_key.clone()),
        ("AWS_DEFAULT_REGION", cfg.aws_region.clone()),
        ("AWS_EC2_METADATA_DISABLED", "true".into()),
        ("AWS_MAX_ATTEMPTS", "2".into()),
    ]
}

/// Env for one `cello` CLI subprocess against `scope_key`'s fleet: the
/// store credentials plus `S3_ENDPOINT`, plus the fleet's operator token
/// when this process ensured it. The in-tree CLIs that dial the node read
/// the token from their own env; bucket-only subcommands ignore it.
///
/// Target-addressed version below ([`cello_cli_env_scoped`]) issues scoped
/// store credentials limited to the addressed prefix instead (stack spec
/// §4.2, real least privilege — the same issuance the release command
/// uses): on installs with scoped credential providers (the bundled RustFS
/// or MinIO) a preview call carries keys that cannot name the production
/// prefix even with a crafted argv or bucket. Root-key installs
/// (single-tenant on root credentials, or `Auto` resolving to AWS) mint
/// no scoped keys: `tenant_process_credentials` returns `None` there and
/// the call falls back to root keys, exactly like the release command.
pub async fn cello_cli_env_scoped(
    pool: &sqlx::SqlitePool,
    cfg: &Config,
    store: crate::data::storage::TargetStore<'_>,
) -> anyhow::Result<Vec<(&'static str, String)>> {
    let scope = store.scope();
    let mut env = match crate::credentials::tenant_process_credentials(pool, cfg, &scope).await? {
        Some(creds) => {
            let mut scoped = vec![
                ("AWS_ACCESS_KEY_ID", creds.access_key),
                ("AWS_SECRET_ACCESS_KEY", creds.secret_key),
                ("AWS_REGION", cfg.aws_region.clone()),
                ("AWS_DEFAULT_REGION", cfg.aws_region.clone()),
                ("AWS_EC2_METADATA_DISABLED", "true".into()),
                ("AWS_MAX_ATTEMPTS", "2".into()),
            ];
            // R2 temporary credentials are unusable without their
            // session token; IAM keys carry none.
            if let Some(token) = creds.session_token {
                scoped.push(("AWS_SESSION_TOKEN", token));
            }
            scoped
        }
        None => aws_env(cfg),
    };
    env.push(("S3_ENDPOINT", cfg.s3_endpoint.clone()));
    if let Some(token) = crate::credentials::cached_operator_token(&scope.key()) {
        env.push((crate::credentials::OPERATOR_TOKEN_ENV, token));
    }
    Ok(env)
}

/// Root-key version of the call above (deploy-plane callers that already
/// scope through their own prefix arguments keep using this).
pub fn cello_cli_env(cfg: &Config, scope_key: &str) -> Vec<(&'static str, String)> {
    let mut env = aws_env(cfg);
    env.push(("S3_ENDPOINT", cfg.s3_endpoint.clone()));
    if let Some(token) = crate::credentials::cached_operator_token(scope_key) {
        env.push((crate::credentials::OPERATOR_TOKEN_ENV, token));
    }
    env
}

/// Connection-pooled HTTP client shared by every S3 call: one pool for the
/// process instead of one Python heap per call.
// Static invariant: the default builder carries no fallible configuration —
// a failure here is a process-start condition, never request data.
static HTTP_CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(|| reqwest::Client::builder().build().expect("reqwest client"));

pub(crate) fn http_client() -> &'static reqwest::Client {
    &HTTP_CLIENT
}

/// Bucket handle for one call: path-style addressing (the bundled RustFS
/// answers path-style; virtual-host would need wildcard DNS) with the
/// endpoint, region and credentials the CLI used.
pub(crate) fn s3_bucket(cfg: &Config, bucket: &str) -> anyhow::Result<(Bucket, Credentials)> {
    let endpoint: reqwest::Url = cfg
        .s3_endpoint
        .parse()
        .with_context(|| format!("S3_ENDPOINT is not a URL: {}", cfg.s3_endpoint))?;
    let handle = Bucket::new(
        endpoint,
        UrlStyle::Path,
        bucket.to_string(),
        cfg.aws_region.clone(),
    )
    .context("S3 bucket handle")?;
    let creds = Credentials::new(
        cfg.aws_access_key_id.clone(),
        cfg.aws_secret_access_key.clone(),
    );
    Ok((handle, creds))
}

/// Rich S3 failure: HTTP status plus the store's XML error body, with the
/// [`S3NotFound`] marker attached for a genuinely missing object (see
/// [`s3_err_msg`]) so [`is_not_found`] classifies without scanning the
/// message the key rides in.
async fn s3_err(
    op: &str,
    target: &str,
    resp: reqwest::Response,
    timeout: Duration,
) -> anyhow::Error {
    let status = resp.status().as_u16();
    let body = bounded_text_or_empty(resp, timeout).await;
    s3_err_msg(op, target, status, &body)
}

/// Body read bounded by the request's own timeout. reqwest's total timeout
/// already covers streaming, but the bound stays explicit at each call site
/// instead of relying on client internals — a stalled body after delivered
/// headers must fail like a stalled send, never hang the caller.
async fn bounded_text(
    resp: reqwest::Response,
    timeout: Duration,
    what: &str,
) -> anyhow::Result<String> {
    let bytes = tokio::time::timeout(timeout, resp.bytes())
        .await
        .map_err(|_| anyhow::anyhow!("{what} timed out after {}s", timeout.as_secs()))?
        .with_context(|| what.to_string())?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Same bound for error bodies, which stay best-effort: garbage (or no body
/// at all) must not hide the status the caller already has.
async fn bounded_text_or_empty(resp: reqwest::Response, timeout: Duration) -> String {
    tokio::time::timeout(timeout, resp.bytes())
        .await
        .ok()
        .and_then(|result| result.ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

/// Same failure without the response: the retryable attempts classify before
/// they would consume the body, so the message is built from parts.
/// Visible to the state tests, which pin the missing-vs-misconfigured
/// boundary at the error-construction site.
///
/// Only a non-5xx answer whose body carries the store's `<Code>NoSuchKey</Code>` attaches the
/// [`S3NotFound`] marker. A body naming `<Code>NoSuchBucket</Code>` is a
/// wrong-bucket configuration error, and a 404 with no store code at all (a
/// wrong endpoint path, a proxy or custom-domain page) is a misconfigured
/// endpoint: both stay hard errors even when the status is 404, so boot
/// refuses to start past them. The code match runs on `body`, not on the
/// composed message, so a key that merely contains those words can never
/// count as missing. Bodyless HEAD 404s never reach this constructor
/// (`s3_head_object`/`s3_object_exists` answer `Option`/`bool` directly).
/// A 5xx is never "missing", whatever its body says: a failing store or an
/// intermediary can echo a `NoSuchKey` page, and reading that as absent
/// would boot an empty database that the next upload writes over the good
/// snapshot.
pub(crate) fn s3_err_msg(op: &str, target: &str, status: u16, body: &str) -> anyhow::Error {
    let snippet: String = body.trim().chars().take(300).collect();
    let err = anyhow::anyhow!("s3 {op} {target} failed: HTTP {status} {snippet}");
    if status < 500
        && !body.contains("<Code>NoSuchBucket</Code>")
        && body.contains("<Code>NoSuchKey</Code>")
    {
        err.context(S3NotFound)
    } else {
        err
    }
}

/// How many times an idempotent S3 call is attempted before giving up.
const S3_MAX_ATTEMPTS: u32 = 3;

/// Backoff between S3 attempts: 250 ms doubling per failure plus up to one
/// base of jitter, so a rustfs restart does not get every caller retrying in
/// lockstep.
fn s3_retry_delay(failed: u32) -> Duration {
    let base_ms: u64 = 250 << failed.min(3);
    let jitter_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()) % (base_ms + 1))
        .unwrap_or(0);
    Duration::from_millis(base_ms + jitter_ms)
}

/// One S3 attempt's outcome. Only idempotent calls retry — GET, PUT of a full
/// key (an overwrite, never an append) and LIST — so a repeated attempt can
/// never duplicate or corrupt state.
enum S3Fail {
    /// Worth one more attempt: a 5xx, a SlowDown body, or a request that
    /// never reached the store.
    Retryable(anyhow::Error),
    /// Retrying cannot help: 4xx, auth, local disk, XML parse.
    Final(anyhow::Error),
    /// The store has no versions API (501/`NotImplemented` on `?versions`):
    /// never retried, and never an error either — the key list stays the
    /// authority. Consumed by the versions wrapper below, never by
    /// [`with_s3_retry`] callers.
    Unsupported,
}

/// Run `run` until it succeeds, fails finally, or exhausts
/// [`S3_MAX_ATTEMPTS`] on retryable errors. 4xx responses are never retried:
/// a missing key or a refused credential comes back identically every time.
async fn with_s3_retry<T, F, Fut>(op: &str, target: &str, mut run: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, S3Fail>>,
{
    let mut attempt: u32 = 0;
    loop {
        match run().await {
            Ok(value) => return Ok(value),
            Err(S3Fail::Unsupported) => {
                return Err(anyhow::anyhow!("s3 {op} {target}: versions unsupported"))
            }
            Err(S3Fail::Final(e)) => return Err(e),
            Err(S3Fail::Retryable(e)) => {
                attempt += 1;

                if attempt >= S3_MAX_ATTEMPTS {
                    return Err(e);
                }
                // Visible at the default level: a retried attempt is a stall
                // (a 20 s list timeout, a 5xx) that a slow caller must be able
                // to name, not only a final failure.
                tracing::warn!(op, target, attempt, error = %format!("{e:#}"), "s3 attempt failed; retrying");
                tokio::time::sleep(s3_retry_delay(attempt)).await;
            }
        }
    }
}

/// Classify a non-success status: 5xx and SlowDown may be retried, everything
/// else (including every other 4xx) is final.
fn classify_status(op: &str, target: &str, status: reqwest::StatusCode, body: &str) -> S3Fail {
    let err = s3_err_msg(op, target, status.as_u16(), body);
    if status.is_server_error() || body.contains("SlowDown") {
        S3Fail::Retryable(err)
    } else {
        S3Fail::Final(err)
    }
}

/// Split an `s3://bucket/key` URI (callers pass `cfg.s3_uri(key)` results).
pub(crate) fn split_uri(uri: &str) -> anyhow::Result<(&str, &str)> {
    let rest = uri
        .strip_prefix("s3://")
        .with_context(|| format!("not an S3 URI: {uri}"))?;
    let (bucket, key) = rest
        .split_once('/')
        .with_context(|| format!("S3 URI has no key: {uri}"))?;
    if key.is_empty() {
        bail!("S3 URI has no key: {uri}");
    }
    Ok((bucket, key))
}

/// How long a presigned URL stays valid. The signature is checked when the
/// request starts, so one generous value covers slow streaming uploads.
const PRESIGN_SECS: u64 = 3600;

pub async fn ensure_buckets(cfg: &Config) -> anyhow::Result<()> {
    // Readiness is "the endpoint answers a signed HEAD on the bucket with
    // any non-5xx status". A fresh install has no bucket yet (404) and a BYOB
    // key may lack HEAD rights (403): both mean S3 is up — the create +
    // required HEAD below decide the rest. Waiting for a 2xx here never
    // creates the bucket, so a fresh install could never boot (the e2e lane
    // caught it: `s3 not ready … after 60s` forever).
    let mut ready = false;
    for i in 0..60 {
        if s3_endpoint_up(cfg).await {
            ready = true;
            break;
        }
        if i == 0 || i % 10 == 9 {
            tracing::info!(attempt = i + 1, "waiting for s3");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if !ready {
        bail!("s3 not ready at {} after 60s", cfg.s3_endpoint);
    }

    let bucket = cfg.s3_bucket.as_str();
    // Idempotent create, best-effort like before: a 409 (already owned) or a
    // 403 (BYOB key without create permission on an existing bucket) is fine
    // as long as the required HEAD below passes.
    if let Err(e) = s3_create_bucket(cfg).await {
        tracing::warn!(bucket, error = %format!("{e:#}"), "s3 create-bucket not confirmed (non-fatal)");
    }
    if !s3_head_bucket(cfg).await {
        bail!("head-bucket {bucket}");
    }
    // Versioning is deliberately *suspended*, not enabled. It was meant to
    // protect MANIFEST.json + fleet state from overwrites, but Cello rewrites
    // hot keys continuously and the accumulated history is what takes the
    // install down: this bucket reached 647 objects / 72,390 versions, after
    // which RustFS (rc.6 `ServiceUnavailable`, 1.0.0 `SlowDownRead`) refused
    // to list the prefixes a node validates at boot as soon as one page passed
    // ~100 keys — the control plane and every tenant fleet then died on
    // `bucket unavailable or inaccessible`. The identical keys in a
    // version-free bucket list fine, which is how that was pinned down.
    // Suspending stops new versions while keeping the property that a delete
    // really removes the key: Cello's state is append-only per segment
    // (`ltx/<seq>-<seq>.ltx`) and revert is a sha redeploy, so overwrite
    // protection bought nothing here. Versions already written are expired by
    // the lifecycle rule below. Best-effort: BYOB keys are often scoped
    // without versioning permission.
    match put_bucket_versioning(cfg).await {
        Ok(()) => tracing::info!(bucket, "s3 versioning suspended"),
        Err(e) => {
            tracing::warn!(bucket, error = %format!("{e:#}"), "s3 versioning not set (non-fatal)")
        }
    }
    // Versioning on its own is unbounded: a Cello node rewrites its keys
    // continuously, and this fleet bucket reached 72,390 versions for 647
    // objects within a day. At that size RustFS 1.0.0-rc.6 answers a *flat*
    // listing of the prefixes a node validates at boot (`control/`, `fleets/`)
    // with 503 ServiceUnavailable — 100 keys fine, 500 not — while still
    // reporting itself ready, so the control plane and every tenant fleet die
    // on `bucket unavailable or inaccessible`. Expire noncurrent versions to
    // keep the history bounded, and abort parts an interrupted deploy left
    // behind. Both Filter.Prefix and NoncurrentVersionExpiration are present
    // on purpose: RustFS panics evaluating a rule that omits either. The
    // current version is never expired — that is the fleet's live state.
    // Best-effort like the versioning call above: BYOB keys are often scoped
    // without lifecycle permission.
    match put_bucket_lifecycle(cfg).await {
        Ok(()) => tracing::info!(
            bucket,
            "s3 lifecycle: noncurrent versions expire after a day"
        ),
        Err(e) => {
            tracing::warn!(bucket, error = %format!("{e:#}"), "s3 lifecycle not set (non-fatal)")
        }
    }
    tracing::info!(bucket, "s3 bucket ready (prefixes git/, fleets/)");
    Ok(())
}

/// `HEAD /bucket` probe: true when the bucket exists and the key reaches it.
/// Used for readiness, the required head-bucket check, and `/ready`.
pub async fn s3_head_bucket(cfg: &Config) -> bool {
    let bucket = cfg.s3_bucket.clone();
    crate::telemetry::stats::count_s3("head", 0, 0);
    let Ok((handle, creds)) = s3_bucket(cfg, &bucket) else {
        return false;
    };
    let url = handle
        .head_bucket(Some(&creds))
        .sign(Duration::from_secs(300));
    let Ok(resp) = http_client()
        .head(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    else {
        return false;
    };
    resp.status().is_success()
}

/// Whether the S3 endpoint is serving: a signed HEAD on the bucket gets any
/// HTTP answer below 500 (2xx, 403, 404 all count). Network errors and 5xx
/// (a store still starting) do not.
async fn s3_endpoint_up(cfg: &Config) -> bool {
    let bucket = cfg.s3_bucket.clone();
    crate::telemetry::stats::count_s3("head", 0, 0);
    let Ok((handle, creds)) = s3_bucket(cfg, &bucket) else {
        return false;
    };
    let url = handle
        .head_bucket(Some(&creds))
        .sign(Duration::from_secs(300));
    let Ok(resp) = http_client()
        .head(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    else {
        return false;
    };
    !resp.status().is_server_error()
}

/// Idempotent bucket create. Outside `us-east-1` S3 requires the
/// `LocationConstraint` body the CLI used to send.
async fn s3_create_bucket(cfg: &Config) -> anyhow::Result<()> {
    let bucket = cfg.s3_bucket.clone();
    let (handle, creds) = s3_bucket(cfg, &bucket)?;
    let url = handle.create_bucket(&creds).sign(Duration::from_secs(300));
    let body = if cfg.aws_region == "us-east-1" {
        String::new()
    } else {
        format!(
            r#"<CreateBucketConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><LocationConstraint>{}</LocationConstraint></CreateBucketConfiguration>"#,
            cfg.aws_region
        )
    };
    let resp = http_client()
        .put(url)
        .body(body)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .context("s3 CreateBucket")?;
    if resp.status().is_success() {
        return Ok(());
    }
    Err(s3_err("create-bucket", &bucket, resp, Duration::from_secs(15)).await)
}

/// SigV4 `Authorization` header for the bucket-config PUTs rusty-s3 has no
/// action for (versioning, lifecycle). Presigned URLs cannot carry a request
/// body portably, so these two calls sign the headers instead.
#[allow(clippy::too_many_arguments)]
fn sigv4_authorization(
    method: &str,
    canonical_uri: &str,
    canonical_qs: &str,
    canonical_headers: &str,
    signed_headers: &str,
    amz_date: &str,
    date_stamp: &str,
    region: &str,
    service: &str,
    payload_hash: &str,
    access_key: &str,
    secret_key: &str,
) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::{Digest, Sha256};
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_qs}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let mut hasher = Sha256::new();
    hasher.update(canonical_request.as_bytes());
    let hashed: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{hashed}");
    let sign = |key: &[u8], msg: &[u8]| {
        // Static invariant: HMAC accepts keys of any length, so construction never fails.
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("hmac key");
        mac.update(msg);
        mac.finalize().into_bytes().to_vec()
    };
    let k_date = sign(
        format!("AWS4{secret_key}").as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = sign(&k_date, region.as_bytes());
    let k_service = sign(&k_region, service.as_bytes());
    let k_signing = sign(&k_service, b"aws4_request");
    let signature: String = sign(&k_signing, string_to_sign.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
    )
}

/// One header-signed PUT to `/{bucket}?{subresource}` (versioning/lifecycle).
async fn put_bucket_config(cfg: &Config, subresource: &str, body: &str) -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let endpoint: reqwest::Url = cfg
        .s3_endpoint
        .parse()
        .with_context(|| format!("S3_ENDPOINT is not a URL: {}", cfg.s3_endpoint))?;
    let host = endpoint.host_str().context("S3_ENDPOINT has no host")?;
    // The signed `host` must be what the client sends: bare host on default
    // ports, host:port otherwise (reqwest's own Host header matches this).
    let host_header = match endpoint.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    let now = chrono::Utc::now();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    let payload_hash: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let canonical_uri = format!("/{}", cfg.s3_bucket);
    let canonical_qs = format!("{subresource}=");
    let canonical_headers =
        format!("host:{host_header}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
    let auth = sigv4_authorization(
        "PUT",
        &canonical_uri,
        &canonical_qs,
        &canonical_headers,
        "host;x-amz-content-sha256;x-amz-date",
        &amz_date,
        &date_stamp,
        &cfg.aws_region,
        "s3",
        &payload_hash,
        &cfg.aws_access_key_id,
        &cfg.aws_secret_access_key,
    );
    let url = format!(
        "{}{canonical_uri}?{subresource}",
        cfg.s3_endpoint.trim_end_matches('/')
    );
    let resp = http_client()
        .put(url)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", payload_hash)
        .header("Authorization", auth)
        .body(body.to_string())
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .with_context(|| format!("s3 put-bucket-{subresource}"))?;
    if resp.status().is_success() {
        return Ok(());
    }
    Err(s3_err(
        "put-bucket-config",
        subresource,
        resp,
        Duration::from_secs(15),
    )
    .await)
}

async fn put_bucket_versioning(cfg: &Config) -> anyhow::Result<()> {
    put_bucket_config(
        cfg,
        "versioning",
        r#"<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>Suspended</Status></VersioningConfiguration>"#,
    )
    .await
}

async fn put_bucket_lifecycle(cfg: &Config) -> anyhow::Result<()> {
    // Same rule the CLI sent as JSON: noncurrent versions expire after a day,
    // abandoned multipart uploads abort. Filter.Prefix stays (empty): RustFS
    // panics evaluating a rule that omits it (see ensure_buckets).
    put_bucket_config(
        cfg,
        "lifecycle",
        r#"<LifecycleConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Rule><ID>noite-fleet-retention</ID><Status>Enabled</Status><Filter><Prefix></Prefix></Filter><NoncurrentVersionExpiration><NoncurrentDays>1</NoncurrentDays></NoncurrentVersionExpiration><AbortIncompleteMultipartUpload><DaysAfterInitiation>1</DaysAfterInitiation></AbortIncompleteMultipartUpload></Rule></LifecycleConfiguration>"#,
    )
    .await
}

/// Stream one object to `dest` (bundles, snapshots, manifests). The body is
/// written chunk by chunk, never buffered whole.
///
/// Retried on 5xx/SlowDown/transport only, never on 4xx: a missing key comes
/// back identically every time, while one transient 503 used to fail the
/// whole deploy/restore/compaction.
async fn s3_get_to_file(
    cfg: &Config,
    bucket_name: &str,
    key: &str,
    dest: &Path,
    timeout: Duration,
) -> anyhow::Result<u64> {
    with_s3_retry("download", key, || {
        get_once(cfg, bucket_name, key, dest, timeout)
    })
    .await
}

async fn get_once(
    cfg: &Config,
    bucket_name: &str,
    key: &str,
    dest: &Path,
    timeout: Duration,
) -> Result<u64, S3Fail> {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;
    let (handle, creds) = s3_bucket(cfg, bucket_name).map_err(S3Fail::Final)?;
    let url = handle
        .get_object(Some(&creds), key)
        .sign(Duration::from_secs(PRESIGN_SECS));
    let resp = match http_client().get(url).timeout(timeout).send().await {
        Ok(resp) => resp,
        Err(e) => {
            // `without_url`: reqwest's Display carries the full presigned URL
            // (access-key id plus a live signature), and this text reaches the
            // caller through the S3 error chain.
            let e = e.without_url();
            return Err(S3Fail::Retryable(anyhow::anyhow!(
                "s3 download {key} transport: {e:#}"
            )));
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        let body = bounded_text_or_empty(resp, timeout).await;
        return Err(classify_status("download", key, status, &body));
    }
    // Created per attempt, so a retry truncates the partial body instead of
    // appending a second copy after it.
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| S3Fail::Final(anyhow::anyhow!("create {}: {e:#}", dest.display())))?;
    let mut stream = resp.bytes_stream();
    let mut bytes = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(e) => {
                // Same presigned-URL leak as the send error above.
                let e = e.without_url();
                return Err(S3Fail::Retryable(anyhow::anyhow!(
                    "s3 download {key} body: {e:#}"
                )));
            }
        };
        bytes += chunk.len() as u64;
        file.write_all(&chunk)
            .await
            .map_err(|e| S3Fail::Final(anyhow::anyhow!("write download: {e:#}")))?;
    }
    file.flush()
        .await
        .map_err(|e| S3Fail::Final(anyhow::anyhow!("flush download: {e:#}")))?;
    crate::telemetry::stats::count_s3("download", 0, bytes);
    Ok(bytes)
}

/// Chunked file body for PUT: 32 KiB pieces read as the request drains, so
/// bundles and snapshots never sit whole in memory.
struct FileChunks {
    file: tokio::fs::File,
}

impl futures::Stream for FileChunks {
    type Item = std::io::Result<bytes::Bytes>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;
        use tokio::io::AsyncRead;
        let mut buf = [0u8; 32 * 1024];
        let mut read_buf = tokio::io::ReadBuf::new(&mut buf);
        match std::pin::Pin::new(&mut self.file).poll_read(cx, &mut read_buf) {
            Poll::Ready(Ok(())) => {
                let filled = read_buf.filled();
                if filled.is_empty() {
                    Poll::Ready(None)
                } else {
                    Poll::Ready(Some(Ok(bytes::Bytes::copy_from_slice(filled))))
                }
            }
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Stream one file to `key` with its length up front (S3 needs it).
///
/// Retried like the download: a full-key PUT is an overwrite, so repeating
/// one is idempotent.
async fn s3_put_file(
    cfg: &Config,
    bucket_name: &str,
    key: &str,
    src: &Path,
    timeout: Duration,
) -> anyhow::Result<u64> {
    with_s3_retry("upload", key, || {
        put_once(cfg, bucket_name, key, src, timeout)
    })
    .await
}

async fn put_once(
    cfg: &Config,
    bucket_name: &str,
    key: &str,
    src: &Path,
    timeout: Duration,
) -> Result<u64, S3Fail> {
    let (handle, creds) = s3_bucket(cfg, bucket_name).map_err(S3Fail::Final)?;
    // Opened per attempt: the streaming body consumes the file, so a retry
    // must re-read it instead of uploading the first attempt's EOF.
    let file = tokio::fs::File::open(src)
        .await
        .map_err(|e| S3Fail::Final(anyhow::anyhow!("open {}: {e:#}", src.display())))?;
    let len = file
        .metadata()
        .await
        .map_err(|e| S3Fail::Final(anyhow::anyhow!("stat upload: {e:#}")))?
        .len();
    let url = handle
        .put_object(Some(&creds), key)
        .sign(Duration::from_secs(PRESIGN_SECS));
    let resp = match http_client()
        .put(url)
        .header(reqwest::header::CONTENT_LENGTH, len)
        .body(reqwest::Body::wrap_stream(FileChunks { file }))
        .timeout(timeout)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            // `without_url`: reqwest's Display carries the full presigned URL
            // (access-key id plus a live signature), and this text reaches
            // the caller through the S3 error chain.
            let e = e.without_url();
            return Err(S3Fail::Retryable(anyhow::anyhow!(
                "s3 upload {key} transport: {e:#}"
            )));
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        let body = bounded_text_or_empty(resp, timeout).await;
        return Err(classify_status("upload", key, status, &body));
    }
    crate::telemetry::stats::count_s3("upload", len, 0);
    Ok(len)
}

pub async fn s3_cp_download(cfg: &Config, uri: &str, dest: &Path) -> anyhow::Result<()> {
    let (bucket, key) = split_uri(uri)?;
    s3_get_to_file(cfg, bucket, key, dest, Duration::from_secs(30))
        .await
        .map(|_| ())
}

pub async fn s3_cp_upload(cfg: &Config, src: &Path, key: &str) -> anyhow::Result<()> {
    let bucket = cfg.s3_bucket.clone();
    s3_put_file(cfg, &bucket, key, src, Duration::from_secs(70))
        .await
        .map(|_| ())
}

/// A presigned GET URL for one instance-bucket key, signed against the public
/// endpoint so the caller's browser (or Outer) can fetch it directly. Pure
/// signing, no I/O: works offline and never touches the object. The caller
/// gates access before minting — the URL itself carries the full read.
pub(crate) fn s3_presign_get(cfg: &Config, key: &str, ttl: Duration) -> anyhow::Result<String> {
    let endpoint: reqwest::Url = cfg.s3_public_endpoint.parse().with_context(|| {
        format!(
            "S3_PUBLIC_ENDPOINT is not a URL: {}",
            cfg.s3_public_endpoint
        )
    })?;
    let handle = Bucket::new(
        endpoint,
        UrlStyle::Path,
        cfg.s3_bucket.clone(),
        cfg.aws_region.clone(),
    )
    .context("S3 bucket handle")?;
    let creds = Credentials::new(
        cfg.aws_access_key_id.clone(),
        cfg.aws_secret_access_key.clone(),
    );
    Ok(handle.get_object(Some(&creds), key).sign(ttl).to_string())
}

pub async fn s3_delete_key(cfg: &Config, key: &str) -> anyhow::Result<()> {
    let bucket = cfg.s3_bucket.clone();
    let (handle, creds) = s3_bucket(cfg, &bucket)?;
    let url = handle
        .delete_object(Some(&creds), key)
        .sign(Duration::from_secs(300));
    let resp = http_client()
        .delete(url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .context("s3 DELETE")?;
    // Deleting a missing key is a no-op upstream too (`delete-object` on a
    // missing key returns 204), so 404 joins the success set.
    if resp.status().is_success() || resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(());
    }
    Err(s3_err("delete", key, resp, Duration::from_secs(20)).await)
}

/// One S3 object plus the fields the CLI's JSON listing carried for it.
pub(crate) struct S3Object {
    pub(crate) key: String,
    pub(crate) last_modified: String,
    pub(crate) size: u64,
    pub(crate) etag: String,
}

/// The `Contents` entries of one ListObjectsV2 response as the rest of the
/// crate reads them, leaving the prefixes and continuation token in place.
/// ListObjectsV2 requires `Key`, `LastModified`, `Size` and `ETag` on every
/// entry; a store that omits one — or sends an empty tag/date, which is not a
/// value either — is not speaking the protocol, so this fails instead of
/// inventing a version (`git_store` keys objects by ETag) or a size.
fn listed_objects(
    response: &mut rusty_s3::actions::ListObjectsV2Response,
) -> anyhow::Result<Vec<S3Object>> {
    std::mem::take(&mut response.contents)
        .into_iter()
        .map(|o| {
            let key = o.key;
            let missing = |field: &str| anyhow::anyhow!("s3 LIST object {key} has no {field}");

            Ok(S3Object {
                last_modified: o
                    .last_modified
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| missing("LastModified"))?,
                size: o.size.ok_or_else(|| missing("Size"))?,
                etag: o
                    .etag
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| missing("ETag"))?,
                key,
            })
        })
        .collect()
}

/// One native LIST response: one request's common prefixes and the token
/// that continues it. Callers that page keep the token; callers that
/// do not use `s3_list_raw`.
pub(crate) struct S3Page {
    pub(crate) objects: Vec<S3Object>,
    pub(crate) prefixes: Vec<String>,
    pub(crate) next: Option<String>,
}
/// One bounded LIST request (unlike `s3_list_raw`, which merges every page).
pub(crate) async fn s3_list_page(
    cfg: &Config,
    bucket_name: &str,
    prefix: &str,
    delimiter: Option<&str>,
    max_keys: usize,
    continuation: Option<&str>,
) -> anyhow::Result<S3Page> {
    let (handle, creds) = s3_bucket(cfg, bucket_name)?;
    crate::telemetry::stats::count_s3("list", 0, 0);
    let mut action = handle.list_objects_v2(Some(&creds));
    action.with_prefix(prefix.to_string());
    action.with_max_keys(max_keys.clamp(1, 1000));
    if let Some(delimiter) = delimiter {
        action.with_delimiter(delimiter.to_string());
    }
    if let Some(token) = continuation {
        action.with_continuation_token(token.to_string());
    }
    let url = action.sign(Duration::from_secs(300));
    let resp = http_client()
        .get(url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .context("s3 LIST")?;
    if !resp.status().is_success() {
        return Err(s3_err("list", prefix, resp, Duration::from_secs(20)).await);
    }
    let text = bounded_text(resp, Duration::from_secs(20), "s3 LIST body").await?;
    let mut parsed = rusty_s3::actions::ListObjectsV2::parse_response(&text)
        .with_context(|| "s3 LIST XML parse")?;
    Ok(S3Page {
        objects: listed_objects(&mut parsed)?,
        prefixes: parsed
            .common_prefixes
            .into_iter()
            .map(|prefix| prefix.prefix)
            .collect(),
        next: parsed.next_continuation_token,
    })
}

/// One object's size as a HEAD reports it (S3 lists it too, but a
/// single-key lookup has no listing).
pub(crate) struct S3Head {
    pub(crate) size: i64,
}

/// `HEAD` one object: `None` when it does not exist (or the store refused).
pub(crate) async fn s3_head_object(cfg: &Config, bucket: &str, key: &str) -> Option<S3Head> {
    let (handle, creds) = s3_bucket(cfg, bucket).ok()?;
    crate::telemetry::stats::count_s3("head", 0, 0);
    let url = handle
        .head_object(Some(&creds), key)
        .sign(Duration::from_secs(300));
    let resp = http_client()
        .head(url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let size = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    Some(S3Head { size })
}

/// Download one object's whole body into memory.
pub(crate) async fn s3_get_bytes(cfg: &Config, full_key: &str) -> anyhow::Result<Vec<u8>> {
    let dir = work_root(cfg).join("r2-preview");
    tokio::fs::create_dir_all(&dir).await?;
    let dest = dir.join(format!(
        "r2-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    s3_cp_download(cfg, &cfg.s3_uri(full_key), &dest).await?;
    let bytes = tokio::fs::read(&dest).await?;
    let _ = tokio::fs::remove_file(&dest).await;
    Ok(bytes)
}

/// Paginated native LIST (the CLI returned one 1000-key page; every caller
/// handles full arrays, so merging pages is strictly more correct).
///
/// Retried like the download: a listing reads nothing, so repeating one is
/// idempotent. A retry restarts from the first page — pages are small and a
/// partial merge could otherwise duplicate keys.
async fn s3_list_raw(
    cfg: &Config,
    bucket_name: &str,
    prefix: &str,
    delimiter: Option<&str>,
) -> anyhow::Result<(Vec<S3Object>, Vec<String>)> {
    with_s3_retry("list", prefix, || {
        list_once(cfg, bucket_name, prefix, delimiter)
    })
    .await
}

async fn list_once(
    cfg: &Config,
    bucket_name: &str,
    prefix: &str,
    delimiter: Option<&str>,
) -> Result<(Vec<S3Object>, Vec<String>), S3Fail> {
    let mut objects = Vec::new();
    let mut prefixes = Vec::new();
    let mut continuation: Option<String> = None;
    loop {
        let (page_objects, page_prefixes, next) =
            list_page(cfg, bucket_name, prefix, delimiter, continuation.take()).await?;
        objects.extend(page_objects);
        prefixes.extend(page_prefixes);
        continuation = next;
        if continuation.is_none() {
            break;
        }
    }
    Ok((objects, prefixes))
}

/// One `ListObjectsV2` page (up to the store's page size, 1000 by default),
/// plus the token for the next one. Split out so a recursive delete can
/// stream: list a page, delete it, repeat — a caller canceled mid-purge
/// (create's 14 s bound) must have made progress, and a retry must not
/// spend its whole budget re-listing a huge prefix.
async fn list_page(
    cfg: &Config,
    bucket_name: &str,
    prefix: &str,
    delimiter: Option<&str>,
    continuation: Option<String>,
) -> Result<(Vec<S3Object>, Vec<String>, Option<String>), S3Fail> {
    let (handle, creds) = s3_bucket(cfg, bucket_name).map_err(S3Fail::Final)?;
    crate::telemetry::stats::count_s3("list", 0, 0);
    let mut action = handle.list_objects_v2(Some(&creds));
    action.with_prefix(prefix.to_string());
    if let Some(d) = delimiter {
        action.with_delimiter(d.to_string());
    }
    if let Some(t) = continuation {
        action.with_continuation_token(t);
    }
    let url = action.sign(Duration::from_secs(300));
    let resp = match http_client()
        .get(url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            // `without_url`: reqwest's Display carries the full presigned URL
            // (access-key id plus a live signature), and this text reaches the
            // caller through the S3 error chain.
            let e = e.without_url();
            return Err(S3Fail::Retryable(anyhow::anyhow!(
                "s3 list {prefix} transport: {e:#}"
            )));
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        let body = bounded_text_or_empty(resp, Duration::from_secs(20)).await;
        return Err(classify_status("list", prefix, status, &body));
    }
    let text = bounded_text(resp, Duration::from_secs(20), "s3 LIST body")
        .await
        .map_err(S3Fail::Final)?;
    let mut parsed = rusty_s3::actions::ListObjectsV2::parse_response(&text)
        .map_err(|e| S3Fail::Final(anyhow::anyhow!("s3 LIST XML parse: {e:#}")))?;
    let objects = listed_objects(&mut parsed).map_err(S3Fail::Final)?;
    let prefixes = parsed
        .common_prefixes
        .into_iter()
        .map(|p| p.prefix)
        .collect();
    Ok((objects, prefixes, parsed.next_continuation_token))
}

/// The aws CLI's `list-objects-v2 --output json` shape (`Contents[].Key`,
/// `CommonPrefixes[].Prefix`), synthesized from the native listing so every
/// existing parser keeps working unchanged.
fn listings_json(objects: &[S3Object], prefixes: &[String]) -> String {
    let contents: Vec<serde_json::Value> = objects
        .iter()
        .map(|o| {
            serde_json::json!({
                "Key": o.key,
                "LastModified": o.last_modified,
                "Size": o.size,
                "ETag": o.etag,
            })
        })
        .collect();
    let common: Vec<serde_json::Value> = prefixes
        .iter()
        .map(|p| serde_json::json!({ "Prefix": p }))
        .collect();
    serde_json::json!({ "Contents": contents, "CommonPrefixes": common }).to_string()
}

/// One listing page with `/` as the delimiter: `CommonPrefixes` are the
/// directories below `prefix` and `Contents` the files in it. Cheaper than
/// walking every key when only one level matters (telemetry compaction).
pub async fn s3_list_delimited(cfg: &Config, bucket: &str, prefix: &str) -> anyhow::Result<String> {
    let (objects, prefixes) = s3_list_raw(cfg, bucket, prefix, Some("/")).await?;
    Ok(listings_json(&objects, &prefixes))
}

/// One delimited listing as `(keys directly under prefix, child prefixes)`.
/// The telemetry reader walks hour directories with it instead of expanding a
/// glob, so an hour with no files costs one empty page, not a failed query.
pub(crate) async fn s3_list_dir(
    cfg: &Config,
    bucket: &str,
    prefix: &str,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let (objects, prefixes) = s3_list_raw(cfg, bucket, prefix, Some("/")).await?;
    Ok((objects.into_iter().map(|o| o.key).collect(), prefixes))
}

/// Download one object's whole body into memory, refusing to buffer more than
/// `max_bytes`. `Ok(None)` means the key vanished between the listing and the
/// read (a concurrent compaction or Cello's retention sweep): the caller
/// treats that as an idle file, never as a failed pass.
///
/// Unlike [`s3_get_bytes`], this never touches the disk: a telemetry object is
/// decoded from the buffer, so the body streams straight into it. The cap is
/// enforced from `Content-Length` before the body is read and again while it
/// streams, so a store that lies about the length cannot OOM the runner.
pub(crate) async fn s3_get_object(
    cfg: &Config,
    key: &str,
    max_bytes: usize,
) -> anyhow::Result<Option<bytes::Bytes>> {
    match with_s3_retry("download", key, || get_object_once(cfg, key, max_bytes)).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if is_not_found(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn get_object_once(
    cfg: &Config,
    key: &str,
    max_bytes: usize,
) -> Result<bytes::Bytes, S3Fail> {
    use futures::StreamExt;
    let (handle, creds) = s3_bucket(cfg, &cfg.s3_bucket).map_err(S3Fail::Final)?;
    let url = handle
        .get_object(Some(&creds), key)
        .sign(Duration::from_secs(PRESIGN_SECS));
    let resp = match http_client()
        .get(url)
        .timeout(Duration::from_secs(60))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            // `without_url`: reqwest's Display carries the full presigned URL
            // (access-key id plus a live signature), and this text reaches the
            // caller through the S3 error chain.
            let e = e.without_url();
            return Err(S3Fail::Retryable(anyhow::anyhow!(
                "s3 download {key} transport: {e:#}"
            )));
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        let body = bounded_text_or_empty(resp, Duration::from_secs(30)).await;
        return Err(classify_status("download", key, status, &body));
    }
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(S3Fail::Final(anyhow::anyhow!(
            "s3 download {key}: object is larger than the {max_bytes}-byte cap"
        )));
    }
    let mut out = bytes::BytesMut::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(e) => {
                // Same presigned-URL leak as the send error above.
                let e = e.without_url();
                return Err(S3Fail::Retryable(anyhow::anyhow!(
                    "s3 download {key} body: {e:#}"
                )));
            }
        };
        if out.len() + chunk.len() > max_bytes {
            return Err(S3Fail::Final(anyhow::anyhow!(
                "s3 download {key}: object is larger than the {max_bytes}-byte cap"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    crate::telemetry::stats::count_s3("download", 0, out.len() as u64);
    Ok(out.freeze())
}

/// `HEAD` probe: true when the object exists.
pub async fn s3_object_exists(cfg: &Config, bucket: &str, key: &str) -> bool {
    let Ok((handle, creds)) = s3_bucket(cfg, bucket) else {
        return false;
    };
    crate::telemetry::stats::count_s3("head", 0, 0);
    let url = handle
        .head_object(Some(&creds), key)
        .sign(Duration::from_secs(300));
    let Ok(resp) = http_client()
        .head(url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
    else {
        return false;
    };
    resp.status().is_success()
}

/// Batch delete (one `DeleteObjects` POST per 1000 keys). A 200 with per-key
/// `Error` entries is a failure, not a success: access problems surface that
/// way, and ignoring them would pretend a purge worked.
async fn s3_delete_keys(cfg: &Config, bucket_name: &str, keys: &[String]) -> anyhow::Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    crate::telemetry::stats::count_s3("delete", 0, 0);
    let (handle, creds) = s3_bucket(cfg, bucket_name)?;
    for chunk in keys.chunks(1000) {
        s3_delete_keys_chunk(&handle, &creds, bucket_name, chunk.to_vec()).await?;
    }

    Ok(())
}

/// One `DeleteObjects` POST for a single ≤1000-key chunk.
async fn s3_delete_keys_chunk(
    handle: &rusty_s3::Bucket,
    creds: &rusty_s3::Credentials,
    bucket_name: &str,
    chunk: Vec<String>,
) -> anyhow::Result<()> {
    use rusty_s3::actions::{DeleteObjectsResponse, ObjectIdentifier};
    let ids: Vec<ObjectIdentifier> = chunk
        .iter()
        .map(|k| ObjectIdentifier::new(k.clone()))
        .collect();
    let action = handle.delete_objects(Some(creds), ids.iter());
    let url = action.sign(Duration::from_secs(300));
    let (body, md5) = action.body_with_md5();
    let resp = http_client()
        .post(url)
        .header("Content-MD5", md5)
        .body(body)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .context("s3 DeleteObjects")?;
    if !resp.status().is_success() {
        return Err(s3_err("delete-keys", bucket_name, resp, Duration::from_secs(60)).await);
    }
    let text = bounded_text(resp, Duration::from_secs(60), "s3 DeleteObjects body").await?;
    let parsed =
        DeleteObjectsResponse::parse(&text).with_context(|| "s3 DeleteObjects XML parse")?;
    if let Some(first) = parsed.errors.first() {
        anyhow::bail!(
            "s3 delete-keys {bucket_name} failed: {} {}",
            first.code,
            first.message
        );
    }
    Ok(())
}

/// Recursive delete of one telemetry hour directory, keeping the compacted
/// file the copy just wrote.
pub async fn s3_rm_dir_except(
    cfg: &Config,
    bucket: &str,
    prefix: &str,
    keep: &str,
) -> anyhow::Result<()> {
    let (objects, _) = s3_list_raw(cfg, bucket, prefix, None).await?;
    let keep_full = format!("{prefix}{keep}");
    let victims: Vec<String> = objects
        .into_iter()
        .map(|o| o.key)
        .filter(|k| k != &keep_full)
        .collect();
    s3_delete_keys(cfg, bucket, &victims).await
}

/// The store's S3 XML namespace, matching rusty-s3's own derives.
const S3_XMLNS: &str = "http://s3.amazonaws.com/doc/2006-03-01/";

/// One version (or delete marker) listed under a prefix: the key plus the
/// version id a versioned delete must name to remove it for good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct S3Version {
    pub(crate) key: String,
    pub(crate) version_id: String,
}

/// The `Version`/`DeleteMarker` entries of one `ListVersionsResult` page.
/// `MarkerEntry` is a distinct type on purpose: instant-xml matches repeated
/// elements by the item type's rename, so a `Vec<VersionEntry>` field
/// renamed `DeleteMarker` silently skips every marker.
#[derive(instant_xml::FromXml)]
#[xml(rename = "Version", ns(S3_XMLNS))]
struct VersionEntry {
    #[xml(rename = "Key")]
    key: String,
    #[xml(rename = "VersionId")]
    version_id: String,
}

/// A delete marker entry: same shape, different element name (see above).
#[derive(instant_xml::FromXml)]
#[xml(rename = "DeleteMarker", ns(S3_XMLNS))]
struct MarkerEntry {
    #[xml(rename = "Key")]
    key: String,
    #[xml(rename = "VersionId")]
    version_id: String,
}

/// One `ListObjectVersions` page: live versions plus delete markers. Only
/// the entries and no pagination state are kept — every wipe pass re-lists
/// from the start and deletes what it sees, so a pass always makes progress
/// and a retry never re-walks anything (same shape as [`rm_prefix_loop`]).
#[derive(instant_xml::FromXml)]
#[xml(rename = "ListVersionsResult", ns(S3_XMLNS))]
struct VersionsResponse {
    #[xml(rename = "Version")]
    versions: Vec<VersionEntry>,
    #[xml(rename = "DeleteMarker")]
    markers: Vec<MarkerEntry>,
}

/// Same shapes without the S3 namespace: some stores omit it, and a
/// namespace mismatch must not silently read as "no versions".
#[derive(instant_xml::FromXml)]
#[xml(rename = "Version")]
struct VersionEntryNoNs {
    #[xml(rename = "Key")]
    key: String,
    #[xml(rename = "VersionId")]
    version_id: String,
}

/// Bare-namespace delete marker entry (distinct type, same reason).
#[derive(instant_xml::FromXml)]
#[xml(rename = "DeleteMarker")]
struct MarkerEntryNoNs {
    #[xml(rename = "Key")]
    key: String,
    #[xml(rename = "VersionId")]
    version_id: String,
}

/// Same shapes without the S3 namespace: some stores omit it, and a
/// namespace mismatch must not silently read as "no versions".
#[derive(instant_xml::FromXml)]
#[xml(rename = "ListVersionsResult")]
struct VersionsResponseNoNs {
    #[xml(rename = "Version")]
    versions: Vec<VersionEntryNoNs>,
    #[xml(rename = "DeleteMarker")]
    markers: Vec<MarkerEntryNoNs>,
}

/// A store that answers `ListObjectVersions` with 501/`NotImplemented` has
/// no versions to report (R2): the key list stays the authority. Observed
/// once per process — every wipe pass and every verify re-lists, and paying
/// the retry backoff on each would stall every purge on such a store.
static VERSIONS_UNSUPPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether this process already learned the store has no versions API.
fn versions_unsupported_cached() -> bool {
    VERSIONS_UNSUPPORTED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Record that the store has no versions API. `#[cfg(test)]` reset below
/// (`reset_versions_unsupported_for_tests`) keeps version tests independent.
fn mark_versions_unsupported() {
    VERSIONS_UNSUPPORTED.store(true, std::sync::atomic::Ordering::Relaxed);
}
/// Forget the cached unsupported answer (tests only): the flag is
/// process-wide, so each versions test resets it first — and the versions
/// tests serialize on [`versions_test_lock`] — instead of leaking a 501
/// stub's answer into a test that needs a real versions list.
#[cfg(test)]
fn reset_versions_unsupported_for_tests() {
    VERSIONS_UNSUPPORTED.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Serialize the versions tests: they share the process-wide unsupported
/// cache (and per-test stub ports), so parallel runs would flake each other
/// through a reset in one test and a cached answer in another. An async
/// mutex: the guard is held across the wipe awaits by design.
#[cfg(test)]
async fn versions_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

/// Percent-encode one query value (RFC 3986 unreserved set): the versions
/// list is header-signed, so the canonical query string and the request URL
/// must carry byte-identical encoding.
fn encode_qs_value(value: &str) -> String {
    const UNRESERVED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.~";
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if UNRESERVED.contains(byte) {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// One `ListObjectVersions` page (up to 1000 entries) under `prefix`,
/// filtered to **null version ids only** (null markers and null versions):
/// the residue an unversioned `DeleteObjects` leaves on suspended-versioning
/// stores. On a versioning-enabled bucket real versions carry non-null ids —
/// deleting those would destroy history operators may rely on, and wiping
/// them is not what makes the loop terminate (the key listing stays the
/// authority there), so they are never touched: history survives and the
/// wipe still finishes.
///
/// A store without versions support (501 or a `NotImplemented` code, e.g.
/// R2) answers `Err(S3Fail::Unsupported)`: no versions residue can exist
/// there, so the key list stays the authority. Every other failure (a 403,
/// auth, transport, 5xx, XML parse) is a real error — the caller decides
/// whether it is fatal (verified wipes) or a warn-and-trust-keys degrade.
/// Only 501/`NotImplemented` is ever read as "unsupported": a 403 (bad
/// signature, clock skew, missing permission) must never silently fall back
/// to trusting the key list.
async fn list_versions_page(
    cfg: &Config,
    bucket_name: &str,
    prefix: &str,
) -> Result<Vec<S3Version>, S3Fail> {
    if versions_unsupported_cached() {
        return Err(S3Fail::Unsupported);
    }
    let now = chrono::Utc::now();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let canonical_qs = format!("max-keys=1000&prefix={}&versions=", encode_qs_value(prefix));
    let endpoint: reqwest::Url = cfg
        .s3_endpoint
        .parse()
        .map_err(|_| S3Fail::Final(anyhow::anyhow!("S3_ENDPOINT is not a URL")))?;
    let host = endpoint
        .host_str()
        .ok_or_else(|| S3Fail::Final(anyhow::anyhow!("S3_ENDPOINT has no host")))?;
    let host_header = match endpoint.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    // Empty-body SHA-256, matching the bucket-config PUTs.
    let payload_hash =
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string();
    let canonical_headers =
        format!("host:{host_header}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
    /// The SigV4 canonical resource for the header-signed versions list: the
    /// bucket this call actually lists (not the config default — callers pass
    /// other buckets), prefixed by any path the endpoint URL carries. Both must
    /// match the request URL byte for byte or the store answers 403, which the
    /// caller must see as an error rather than "no versions support".
    fn canonical_list_versions_resource(endpoint: &reqwest::Url, bucket_name: &str) -> String {
        let path = endpoint.path().trim_matches('/');
        if path.is_empty() {
            format!("/{bucket_name}")
        } else {
            format!("/{path}/{bucket_name}")
        }
    }
    let auth = sigv4_authorization(
        "GET",
        &canonical_list_versions_resource(&endpoint, bucket_name),
        &canonical_qs,
        &canonical_headers,
        "host;x-amz-content-sha256;x-amz-date",
        &amz_date,
        &date_stamp,
        &cfg.aws_region,
        "s3",
        &payload_hash,
        &cfg.aws_access_key_id,
        &cfg.aws_secret_access_key,
    );
    let url = format!(
        "{}/{}?{}",
        cfg.s3_endpoint.trim_end_matches('/'),
        bucket_name,
        canonical_qs
    );
    let resp = http_client()
        .get(url)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", payload_hash)
        .header("Authorization", auth)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| {
            S3Fail::Retryable(anyhow::anyhow!(
                "s3 list-versions {prefix} transport: {e:#}"
            ))
        })?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = bounded_text_or_empty(resp, Duration::from_secs(20)).await;
        // Only "no versions API" degrades: 501, or a body carrying the
        // store's own `NotImplemented` code. Anything else — a 403 (bad
        // signature, clock skew, missing `ListBucketVersions` permission), a
        // 404, a 5xx — is a real failure the caller must see.
        if status == reqwest::StatusCode::NOT_IMPLEMENTED
            || body.contains("<Code>NotImplemented</Code>")
        {
            mark_versions_unsupported();
            tracing::warn!(prefix, status = %status.as_u16(), "s3 list-versions unsupported; trusting the key list");
            return Err(S3Fail::Unsupported);
        }
        return Err(classify_status("list-versions", prefix, status, &body));
    }
    let text = bounded_text(resp, Duration::from_secs(20), "s3 versions body")
        .await
        .map_err(S3Fail::Final)?;
    // Some stores omit the S3 namespace: try the namespaced shape first,
    // then the bare one. A body that parses as neither is a failure, never
    // an empty page — silently trusting the key list is what hid the
    // residue this wipe exists to clear.
    let listed: Vec<S3Version> =
        if let Ok(parsed) = instant_xml::from_str::<VersionsResponse>(&text) {
            parsed
                .versions
                .into_iter()
                .map(|e| S3Version {
                    key: e.key,
                    version_id: e.version_id,
                })
                .chain(parsed.markers.into_iter().map(|e| S3Version {
                    key: e.key,
                    version_id: e.version_id,
                }))
                .collect()
        } else if let Ok(parsed) = instant_xml::from_str::<VersionsResponseNoNs>(&text) {
            parsed
                .versions
                .into_iter()
                .map(|e| S3Version {
                    key: e.key,
                    version_id: e.version_id,
                })
                .chain(parsed.markers.into_iter().map(|e| S3Version {
                    key: e.key,
                    version_id: e.version_id,
                }))
                .collect()
        } else {
            return Err(S3Fail::Final(anyhow::anyhow!(
                "s3 versions XML parse: neither namespaced nor bare ListVersionsResult parsed"
            )));
        };
    // Null version ids only: null markers and null versions are the
    // suspended-versioning residue this wipe clears. Real versions on a
    // versioning-enabled bucket carry non-null ids and are never touched —
    // history survives, and the key listing stays the authority there.
    let out: Vec<S3Version> = listed
        .into_iter()
        .filter(|e| e.version_id == "null")
        .collect();
    crate::telemetry::stats::count_s3("list", 0, 0);
    Ok(out)
}

/// One versioned `DeleteObjects` POST for a single ≤1000-entry chunk: every
/// entry names its version id, so the store removes the version (or marker)
/// itself instead of layering another marker over it. A 200 with per-key
/// `Error` entries is a failure, like the unversioned chunk delete.
async fn s3_delete_versioned_chunk(
    handle: &rusty_s3::Bucket,
    creds: &rusty_s3::Credentials,
    bucket_name: &str,
    chunk: Vec<S3Version>,
) -> anyhow::Result<()> {
    use rusty_s3::actions::{DeleteObjectsResponse, ObjectIdentifier};
    let ids: Vec<ObjectIdentifier> = chunk
        .into_iter()
        .map(|v| ObjectIdentifier {
            key: v.key,
            version_id: Some(v.version_id),
        })
        .collect();
    let action = handle.delete_objects(Some(creds), ids.iter());
    let url = action.sign(Duration::from_secs(300));
    let (body, md5) = action.body_with_md5();
    let resp = http_client()
        .post(url)
        .header("Content-MD5", md5)
        .body(body)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .context("s3 DeleteObjects")?;
    if !resp.status().is_success() {
        return Err(s3_err(
            "delete-versions",
            bucket_name,
            resp,
            Duration::from_secs(60),
        )
        .await);
    }
    let text = bounded_text(resp, Duration::from_secs(60), "s3 DeleteObjects body").await?;
    let parsed =
        DeleteObjectsResponse::parse(&text).with_context(|| "s3 DeleteObjects XML parse")?;
    if let Some(first) = parsed.errors.first() {
        anyhow::bail!(
            "s3 delete-versions {bucket_name} failed: {} {}",
            first.code,
            first.message
        );
    }
    Ok(())
}

/// Versioned delete of every listed version/marker (chunked ≤1000). Empty
/// input is a no-op, like the unversioned batch delete.
async fn s3_delete_versioned(
    cfg: &Config,
    bucket_name: &str,
    versions: &[S3Version],
) -> anyhow::Result<()> {
    if versions.is_empty() {
        return Ok(());
    }
    crate::telemetry::stats::count_s3("delete", 0, 0);
    let (handle, creds) = s3_bucket(cfg, bucket_name)?;
    for chunk in versions.chunks(1000) {
        s3_delete_versioned_chunk(&handle, &creds, bucket_name, chunk.to_vec()).await?;
    }
    Ok(())
}

/// The smallest gap between two batches of a **background** wipe. A
/// `DeleteObjects` is the heaviest request this process sends; back-to-back
/// batches kept a bundled RustFS busy enough on a 2 GB host that a tenant
/// deploy's own S3 client (Cello's `object_store`) timed out sending requests
/// (owner report, 2026-11-12). Pacing a background wipe is cheap; a starved
/// deploy is not.
const WIPE_BATCH_GAP: Duration = Duration::from_millis(50);

/// How many keys one background-wipe `DeleteObjects` carries. Smaller than the
/// store's 1000-key page on purpose: a 1000-key delete blocks a small store for
/// seconds, and every other S3 caller (a deploy, a create's credential mint)
/// queues behind it.
const WIPE_BATCH_KEYS: usize = 250;

/// The pacing state of **every** background wipe in this process: the previous
/// batch's start. One token, held across the batch request itself, so concurrent
/// background wipes (N deletes and the resume pass) cannot multiply the store's
/// load: one `DeleteObjects` of a background wipe is in flight at a time, with
/// [`WIPE_BATCH_GAP`] between starts. The create/rename authoritative wipe and
/// request-path wipes never take it: they run for a slug their caller already
/// holds the guard for, and must not queue behind another tenant's background
/// wipe (that wait is the create-blocking bug this PR fixes).
struct WipePace;

impl WipePace {
    /// Wait out the process-wide gap between background-wipe batches.
    /// `false`: `stop` was asked while waiting, so the batch was not sent.
    async fn wait_pace(stop: &(dyn Fn() -> bool + Send + Sync)) -> bool {
        static PACE: std::sync::LazyLock<tokio::sync::Mutex<Option<tokio::time::Instant>>> =
            std::sync::LazyLock::new(|| tokio::sync::Mutex::new(None));
        let mut last = PACE.lock().await;
        if let Some(at) = *last {
            let elapsed = at.elapsed();
            if elapsed < WIPE_BATCH_GAP {
                // Observe a stop while waiting for the pace, without waking
                // once per slice for nothing.
                let deadline = tokio::time::Instant::now() + (WIPE_BATCH_GAP - elapsed);
                loop {
                    if stop() {
                        return false;
                    }
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        break;
                    }
                    tokio::time::sleep((deadline - now).min(Duration::from_millis(10))).await;
                }
            }
        }
        // Checked *after* the wait and immediately before sending: the pause
        // is exactly where a create's stop arrives.
        if stop() {
            return false;
        }
        *last = Some(tokio::time::Instant::now());
        // Held across the request: releasing it first would let N wipes send
        // their batches concurrently, which is the load this exists to cap.
        true
    }

    /// Run one background-wipe batch under the process-wide pace. `false`:
    /// `stop` was asked while this batch waited for the pace, so it was not
    /// sent — a create that wants the slug must not queue behind unrelated
    /// wipes, and a stopped wipe must not add one more batch.
    async fn run_batch(
        &self,
        cfg: &Config,
        bucket: &str,
        keys: &[String],
        stop: &(dyn Fn() -> bool + Send + Sync),
    ) -> anyhow::Result<bool> {
        if !Self::wait_pace(stop).await {
            return Ok(false);
        }
        s3_delete_keys(cfg, bucket, keys).await?;
        Ok(true)
    }

    /// The versioned twin of [`WipePace::run_batch`]: one paced batch of
    /// version-id deletes (markers included), same stop semantics.
    async fn run_batch_versioned(
        &self,
        cfg: &Config,
        bucket: &str,
        versions: &[S3Version],
        stop: &(dyn Fn() -> bool + Send + Sync),
    ) -> anyhow::Result<bool> {
        if !Self::wait_pace(stop).await {
            return Ok(false);
        }
        s3_delete_versioned(cfg, bucket, versions).await?;
        Ok(true)
    }
}

/// Recursive delete of one prefix (deleted-ref cleanup, environment teardown).
/// Empty prefixes are a no-op, so retries after a partial delete stay quiet.
/// A request-path wipe is not paced: the caller already bounds it, and it must
/// never queue behind a background purge.
pub async fn s3_rm_prefix(cfg: &Config, bucket: &str, prefix: &str) -> anyhow::Result<()> {
    rm_prefix_loop(cfg, bucket, prefix, &|| false, None, false).await?;
    Ok(())
}

/// [`s3_rm_prefix_verified`] that keeps a subtree: every key (and version)
/// under one of `keep` (relative to `prefix`, e.g. `noite-uploads/`) is
/// never deleted, and the final proof passes when only kept keys/versions
/// remain. The source-migration purge uses it so Void drive-upload artifacts
/// (`git/<slug>/noite-uploads/`, owned by the transfer slice) survive the
/// legacy WAL deletion.
pub async fn s3_rm_prefix_except_verified(
    cfg: &Config,
    bucket: &str,
    prefix: &str,
    keep: &[&str],
) -> anyhow::Result<()> {
    let keeps: Vec<String> = keep.iter().map(|k| format!("{prefix}{k}")).collect();
    let kept = |key: &str| keeps.iter().any(|k| key.starts_with(k.as_str()));
    for _ in 0..4 {
        let (objects, _, _) = with_s3_retry("list", prefix, || {
            list_page(cfg, bucket, prefix, None, None)
        })
        .await?;
        let mut warned = false;
        let versions = list_versions_lenient(cfg, bucket, prefix, &mut warned, true).await?;
        let victims: Vec<String> = objects
            .into_iter()
            .map(|o| o.key)
            .filter(|k| !kept(k))
            .collect();
        let victim_versions: Vec<S3Version> =
            versions.into_iter().filter(|v| !kept(&v.key)).collect();
        if victims.is_empty() && victim_versions.is_empty() {
            // Prove nothing unkept survived: re-list once so a write that
            // landed mid-wipe is seen instead of trusted away.
            let (residue, _, _) = with_s3_retry("list", prefix, || {
                list_page(cfg, bucket, prefix, None, None)
            })
            .await?;
            if residue.into_iter().map(|o| o.key).all(|k| kept(&k)) {
                return Ok(());
            }
            continue;
        }
        for chunk in victims.chunks(1000) {
            s3_delete_keys(cfg, bucket, chunk).await?;
        }
        for chunk in victim_versions.chunks(1000) {
            s3_delete_versioned(cfg, bucket, chunk).await?;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    anyhow::bail!(
        "s3 clear prefix {prefix} except {} incomplete after retries",
        keep.join(", ")
    )
}

/// Empty `prefix`, then prove it: re-list keys **and versions** and retry
/// while either remains, so a write that lands mid-wipe (a dying fleet
/// flushing on its way out) is caught by the next pass instead of surviving
/// silently. Bounded: after the retries residue bails naming what remains,
/// failing the caller closed (the row stays, the next delete retries)
/// instead of reporting a clean wipe over a dirty prefix.
///
/// The versions half matters on the bundled store: its suspended versioning
/// still records a null delete marker (plus the on-disk remnant) for every
/// key an unversioned delete removes. The key list reads empty past that
/// point, so only the versions list proves the prefix truly empty.
pub async fn s3_rm_prefix_verified(cfg: &Config, bucket: &str, prefix: &str) -> anyhow::Result<()> {
    rm_prefix_loop(cfg, bucket, prefix, &|| false, None, true).await?;
    let mut warned = false;
    for _ in 0..3 {
        let (objects, _, _) = with_s3_retry("list", prefix, || {
            list_page(cfg, bucket, prefix, None, None)
        })
        .await?;
        let versions = list_versions_lenient(cfg, bucket, prefix, &mut warned, true).await?;
        if objects.is_empty() && versions.is_empty() {
            return Ok(());
        }
        rm_prefix_loop(cfg, bucket, prefix, &|| false, None, true).await?;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let (objects, _, _) = with_s3_retry("list", prefix, || {
        list_page(cfg, bucket, prefix, None, None)
    })
    .await?;
    let versions = list_versions_lenient(cfg, bucket, prefix, &mut warned, true).await?;
    if objects.is_empty() && versions.is_empty() {
        return Ok(());
    }
    let sample: Vec<&str> = objects.iter().take(5).map(|o| o.key.as_str()).collect();
    let version_sample: Vec<String> = versions
        .iter()
        .take(5)
        .map(|v| format!("{}#{}", v.key.as_str(), v.version_id.as_str()))
        .collect();
    anyhow::bail!(
        "s3 clear prefix {prefix} incomplete after retries: {} object(s) and {} version(s) remain (e.g. {}; versions e.g. {})",
        objects.len(),
        versions.len(),
        sample.join(", "),
        version_sample.join(", ")
    );
}

/// One versions page with the retry policy and the per-process unsupported
/// cache applied: `Ok(None)` when the store has no versions API (nothing to
/// clear, so the key list stays the authority), `Ok(Some)` with the null-id
/// entries otherwise. Only 501/`NotImplemented` ever becomes `None` — every
/// other failure (a 403 included) is an error the caller must see.
async fn list_versions_cached(
    cfg: &Config,
    bucket: &str,
    prefix: &str,
) -> anyhow::Result<Option<Vec<S3Version>>> {
    if versions_unsupported_cached() {
        return Ok(None);
    }
    with_s3_retry("list-versions", prefix, || async {
        match list_versions_page(cfg, bucket, prefix).await {
            Ok(versions) => Ok(Some(versions)),
            Err(S3Fail::Unsupported) => Ok(None),
            Err(other) => Err(other),
        }
    })
    .await
}

/// List one versions page, degrading to empty (once warned) when the store
/// has no versions API — or, outside verified wipes, when the listing
/// itself fails (a 403 from a key that may not list versions, an outage):
/// the key list stays the authority there. Verified wipes pass `strict`:
/// any listing failure fails the wipe loudly instead of trusting the key
/// list over a prefix the store refused to prove empty.
async fn list_versions_lenient(
    cfg: &Config,
    bucket: &str,
    prefix: &str,
    warned: &mut bool,
    strict: bool,
) -> anyhow::Result<Vec<S3Version>> {
    match list_versions_cached(cfg, bucket, prefix).await {
        Ok(None) => {
            if !*warned {
                *warned = true;
                tracing::warn!(
                    prefix,
                    "s3 list-versions unsupported; trusting the key list"
                );
            }
            Ok(Vec::new())
        }
        Ok(Some(versions)) => Ok(versions),
        Err(e) => {
            if strict {
                return Err(e);
            }
            if !*warned {
                *warned = true;
                tracing::warn!(prefix, error = %format!("{e:#}"), "s3 list-versions failed; trusting the key list");
            }
            Ok(Vec::new())
        }
    }
}

/// [`s3_rm_prefix`] for a **background** purge: paced (see
/// [`WIPE_BATCH_GAP`] and [`WipePace`] — the pace is process-wide, so N
/// concurrent wipes cannot multiply the store's load), batches capped at
/// [`WIPE_BATCH_KEYS`], and stoppable between batches — answers `false` when
/// `stop` asked the wipe to end before the prefix was empty. A caller that
/// stops keeps whatever is left and must wipe from scratch later (deletes are
/// idempotent, so a partial wipe is a safe starting point).
///
/// Page by page, never listing the whole prefix first, so a wipe cut by a
/// caller's bound (or a huge telemetry/D1 history) makes progress and a retry
/// never re-walks everything before deleting.
pub async fn s3_rm_prefix_paced(
    cfg: &Config,
    bucket: &str,
    prefix: &str,
    stop: &(dyn Fn() -> bool + Send + Sync),
) -> anyhow::Result<bool> {
    rm_prefix_loop(cfg, bucket, prefix, stop, Some(WipePace), false).await
}

async fn rm_prefix_loop(
    cfg: &Config,
    bucket: &str,
    prefix: &str,
    stop: &(dyn Fn() -> bool + Send + Sync),
    pace: Option<WipePace>,
    strict_versions: bool,
) -> anyhow::Result<bool> {
    let mut warned = false;
    // Set once an ordinary wipe's versioned delete fails: the rest of the
    // loop keeps deleting key pages and stops touching versions.
    let mut versions_off = false;
    loop {
        if stop() {
            return Ok(false);
        }
        let page = with_s3_retry("list", prefix, || {
            list_page(cfg, bucket, prefix, None, None)
        })
        .await?;
        let versions = if versions_off {
            Vec::new()
        } else {
            list_versions_lenient(cfg, bucket, prefix, &mut warned, strict_versions).await?
        };
        if page.0.is_empty() && versions.is_empty() {
            return Ok(true);
        }
        let batch = match &pace {
            Some(_) => WIPE_BATCH_KEYS,
            None => 1000,
        };
        let keys: Vec<String> = page.0.into_iter().map(|o| o.key).collect();
        for chunk in keys.chunks(batch) {
            if stop() {
                return Ok(false);
            }
            match &pace {
                Some(pace) => {
                    if !pace.run_batch(cfg, bucket, chunk, stop).await? {
                        return Ok(false);
                    }
                }
                None => s3_delete_keys(cfg, bucket, chunk).await?,
            }
        }
        // Null markers the unversioned deletes just layered (plus any a dying
        // writer left): a key list alone reads empty past them, so the wipe
        // is not done until these versioned deletes land too.
        for chunk in versions.chunks(batch) {
            if stop() {
                return Ok(false);
            }
            // A versioned delete the credentials cannot perform (a key that
            // allows `DeleteObject` but not `DeleteObjectVersion`, an Object
            // Lock bucket) must not fail app deletes and background purges
            // that used to succeed: warn and stop outside verified wipes,
            // where the same failure fails loudly instead.
            if strict_versions {
                match &pace {
                    Some(pace) => {
                        if !pace.run_batch_versioned(cfg, bucket, chunk, stop).await? {
                            return Ok(false);
                        }
                    }
                    None => s3_delete_versioned(cfg, bucket, chunk).await?,
                }
                continue;
            }
            let deleted = match &pace {
                Some(pace) => pace.run_batch_versioned(cfg, bucket, chunk, stop).await,
                None => s3_delete_versioned(cfg, bucket, chunk).await.map(|()| true),
            };
            match deleted {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(e) => {
                    tracing::warn!(prefix, error = %format!("{e:#}"), "s3 delete-versions failed; continuing with keys only, leaving versions in place");
                    versions_off = true;
                    break;
                }
            }
        }
    }
}

/// Object copy for renames: download to a temp file, upload under the new
/// key, delete the old. No server-side COPY (its header must be signed, which
/// the presigned-URL flow cannot cover); renames are rare enough that the
/// extra hop doesn't matter.
pub async fn s3_copy_key(
    cfg: &Config,
    bucket: &str,
    from_key: &str,
    to_key: &str,
) -> anyhow::Result<()> {
    let tmp = std::env::temp_dir().join(format!("noite-s3-copy-{}", uuid::Uuid::new_v4()));
    s3_get_to_file(cfg, bucket, from_key, &tmp, Duration::from_secs(120)).await?;
    let uploaded = s3_put_file(cfg, bucket, to_key, &tmp, Duration::from_secs(120)).await;
    let _ = tokio::fs::remove_file(&tmp).await;
    uploaded.map(|_| ())
}

pub async fn s3_list_prefix(cfg: &Config, bucket: &str, prefix: &str) -> anyhow::Result<String> {
    let (objects, _) = s3_list_raw(cfg, bucket, prefix, None).await?;
    Ok(listings_json(&objects, &[]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `cello` subprocess env carries the store credentials, the
    /// endpoint, and — once the fleet was ensured — its operator token.
    #[tokio::test]
    async fn cello_cli_env_carries_the_fleet_token() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        sqlx::query(include_str!("../../schema.sql"))
            .execute(&pool)
            .await
            .expect("test schema");
        let cfg = crate::config::config_for_tests();
        let app_id = crate::models::new_id();
        let scope_key = format!("app:{app_id}");
        let bare_owned = cello_cli_env(&cfg, &scope_key);
        let bare: Vec<(&str, &str)> = bare_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert!(
            bare.iter().any(|(k, _)| *k == "AWS_ACCESS_KEY_ID"),
            "store credentials always ride along"
        );
        assert!(
            bare.iter()
                .any(|(k, v)| *k == "S3_ENDPOINT" && *v == cfg.s3_endpoint),
            "the endpoint rides along"
        );
        assert!(
            !bare
                .iter()
                .any(|(k, _)| *k == crate::credentials::OPERATOR_TOKEN_ENV),
            "no token before the fleet was ensured"
        );
        let master = cfg.require_master_key().expect("test master key");
        let token = crate::credentials::operator_token(&pool, master, &scope_key, &app_id)
            .await
            .expect("mint");
        let guarded_owned = cello_cli_env(&cfg, &scope_key);
        let guarded: Vec<(&str, &str)> = guarded_owned
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        assert!(
            guarded
                .iter()
                .any(|(k, v)| *k == crate::credentials::OPERATOR_TOKEN_ENV && *v == token),
            "the ensured fleet's token rides along"
        );
        pool.close().await;
    }

    /// SigV4 header signer, cross-validated on the IAM ListUsers inputs below:
    /// the Rust `hmac` crate, Python's stdlib `hmac` and `openssl dgst`
    /// agree on the signature, and the construction (canonical request,
    /// scope, HMAC chain) follows the normative AWS reference
    /// (`reference_sigv-create-signed-request`). The test pins the value so
    /// refactors cannot drift the bytes the bucket-config PUTs sign.
    #[test]
    fn sigv4_matches_reference_inputs() {
        let auth = sigv4_authorization(
            "GET",
            "/",
            "Action=ListUsers&Version=2010-05-08",
            "content-type:application/x-www-form-urlencoded; charset=utf-8\nhost:iam.amazonaws.com\nx-amz-date:20150830T123600Z\n",
            "content-type;host;x-amz-date",
            "20150830T123600Z",
            "20150830",
            "us-east-1",
            "iam",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date, \
             Signature=33f5dad2191de0cb4b7ab912f876876c2c4f72e2991a458f9499233c7b992438"
        );
    }

    /// The synthesized listing carries exactly what the parsers read
    /// (`Contents[].Key/LastModified/Size`, `CommonPrefixes[].Prefix`).
    #[test]
    fn listings_json_matches_cli_shape() {
        let objects = vec![S3Object {
            key: "git/demo/refs/heads/main/abc1234.bundle".into(),
            last_modified: "2026-09-29T00:00:00.000Z".into(),
            size: 42,
            etag: "\"abc\"".into(),
        }];
        let v: serde_json::Value =
            serde_json::from_str(&listings_json(&objects, &["git/demo/refs/heads/".into()]))
                .unwrap();
        assert_eq!(
            v["Contents"][0]["Key"],
            "git/demo/refs/heads/main/abc1234.bundle"
        );
        assert_eq!(v["Contents"][0]["LastModified"], "2026-09-29T00:00:00.000Z");
        assert_eq!(v["Contents"][0]["Size"], 42);
        assert_eq!(v["CommonPrefixes"][0]["Prefix"], "git/demo/refs/heads/");
        let empty: serde_json::Value = serde_json::from_str(&listings_json(&[], &[])).unwrap();
        assert_eq!(empty["Contents"].as_array().map(Vec::len), Some(0));
    }

    /// A store that omits a required `Contents` field fails the listing
    /// instead of producing an object with an empty ETag (git_store keys
    /// objects by it) or a zero size.
    #[test]
    fn listed_objects_require_protocol_fields() {
        fn response(contents: &str) -> rusty_s3::actions::ListObjectsV2Response {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>b</Name><Prefix></Prefix><KeyCount>1</KeyCount><MaxKeys>1000</MaxKeys>
  <IsTruncated>true</IsTruncated><NextContinuationToken>next</NextContinuationToken>
  {contents}
  <CommonPrefixes><Prefix>git/k/</Prefix></CommonPrefixes>
</ListBucketResult>"#
            );

            rusty_s3::actions::ListObjectsV2::parse_response(&xml).unwrap()
        }

        fn content(etag: &str, last_modified: &str, size: &str) -> String {
            format!(
                "<Contents><Key>k</Key>{last_modified}{etag}{size}<StorageClass>STANDARD</StorageClass></Contents>"
            )
        }

        let mut complete = response(&content(
            "<ETag>\"abc\"</ETag>",
            "<LastModified>2026-09-29T00:00:00.000Z</LastModified>",
            "<Size>42</Size>",
        ));
        let objects = listed_objects(&mut complete).unwrap();
        assert_eq!(objects[0].key, "k");
        assert_eq!(objects[0].size, 42);
        assert_eq!(objects[0].etag, "\"abc\"");
        assert_eq!(objects[0].last_modified, "2026-09-29T00:00:00.000Z");

        // The helper consumes `contents` only: callers still page.
        assert!(complete.contents.is_empty());
        assert_eq!(complete.common_prefixes[0].prefix, "git/k/");
        assert_eq!(complete.next_continuation_token.as_deref(), Some("next"));

        for (field, contents) in [
            (
                "ETag",
                content(
                    "",
                    "<LastModified>2026-09-29T00:00:00.000Z</LastModified>",
                    "<Size>42</Size>",
                ),
            ),
            (
                "LastModified",
                content("<ETag>\"abc\"</ETag>", "", "<Size>42</Size>"),
            ),
            (
                "Size",
                content(
                    "<ETag>\"abc\"</ETag>",
                    "<LastModified>2026-09-29T00:00:00.000Z</LastModified>",
                    "",
                ),
            ),
        ] {
            let mut incomplete = response(&contents);
            let Err(err) = listed_objects(&mut incomplete) else {
                panic!("missing {field} was accepted");
            };
            assert_eq!(err.to_string(), format!("s3 LIST object k has no {field}"));
        }

        for (field, contents) in [
            (
                "ETag",
                content(
                    "<ETag></ETag>",
                    "<LastModified>2026-09-29T00:00:00.000Z</LastModified>",
                    "<Size>42</Size>",
                ),
            ),
            (
                "LastModified",
                content(
                    "<ETag>\"abc\"</ETag>",
                    "<LastModified></LastModified>",
                    "<Size>42</Size>",
                ),
            ),
        ] {
            let mut empty = response(&contents);
            let Err(err) = listed_objects(&mut empty) else {
                panic!("empty {field} was accepted");
            };
            assert_eq!(err.to_string(), format!("s3 LIST object k has no {field}"));
        }
    }

    #[test]
    fn split_uri_rejects_non_keys() {
        assert!(split_uri("s3://b/k").is_ok());
        assert!(split_uri("https://b/k").is_err());
        assert!(split_uri("s3://b/").is_err());
        assert!(split_uri("s3://b").is_err());
    }

    fn is_retryable(fail: S3Fail) -> bool {
        matches!(fail, S3Fail::Retryable(_))
    }

    /// Only 5xx/SlowDown may be retried: a 4xx comes back identically every
    /// time, so retrying one just burns three timeouts before failing.
    #[test]
    fn retry_covers_5xx_and_slowdown_but_never_4xx() {
        use reqwest::StatusCode;
        assert!(is_retryable(classify_status(
            "download",
            "k",
            StatusCode::SERVICE_UNAVAILABLE,
            "ServiceUnavailable"
        )));
        assert!(is_retryable(classify_status(
            "upload",
            "k",
            StatusCode::INTERNAL_SERVER_ERROR,
            ""
        )));
        assert!(is_retryable(classify_status(
            "list",
            "p",
            StatusCode::SERVICE_UNAVAILABLE,
            "<Code>SlowDown</Code>"
        )));
        assert!(!is_retryable(classify_status(
            "download",
            "missing",
            StatusCode::NOT_FOUND,
            "<Code>NoSuchKey</Code>"
        )));
        assert!(!is_retryable(classify_status(
            "upload",
            "k",
            StatusCode::FORBIDDEN,
            "AccessDenied"
        )));
        assert!(!is_retryable(classify_status(
            "list",
            "p",
            StatusCode::BAD_REQUEST,
            "InvalidRequest"
        )));
    }

    /// Backoff grows per failure and stays bounded: three attempts cost
    /// seconds, not minutes, on top of the per-attempt timeout.
    #[test]
    fn retry_delay_backs_off_with_jitter() {
        let first = s3_retry_delay(1);
        let second = s3_retry_delay(2);
        assert!(first >= Duration::from_millis(250));
        assert!(second >= Duration::from_millis(500));
        assert!(second <= Duration::from_millis(2500));
    }

    /// Only the store's own code counts as missing: a body carrying
    /// `<Code>NoSuchKey</Code>` (and no `<Code>NoSuchBucket</Code>`) carries
    /// the marker, while a `NoSuchBucket` body, a codeless 404 (a wrong
    /// endpoint path or proxy page), a 5xx, and a transport failure never
    /// do — even when the key or the message names `404`/`NotFound`. The old
    /// substring arms read those as "start fresh" and callers uploaded an
    /// empty database over a good one.
    #[test]
    fn not_found_ignores_key_names_and_transport_failures() {
        let missing = s3_err_msg("download", "tip.bundle", 404, "<Code>NoSuchKey</Code>");
        assert!(is_not_found(&missing));
        // A missing bucket is a configuration error, never "absent" — even
        // when its status is 404. Restore and claim must refuse to boot past
        // it instead of starting fresh.
        let missing_bucket = s3_err_msg("download", "tip.bundle", 404, "<Code>NoSuchBucket</Code>");
        assert!(!is_not_found(&missing_bucket));
        let missing_bucket_status =
            s3_err_msg("download", "tip.bundle", 403, "<Code>NoSuchBucket</Code>");
        assert!(!is_not_found(&missing_bucket_status));
        // NoSuchKey in the body counts even when the status is not 404.
        let key_code_on_403 = s3_err_msg("download", "tip.bundle", 403, "<Code>NoSuchKey</Code>");
        assert!(is_not_found(&key_code_on_403));
        // A 404 with no store code (a wrong endpoint path, a proxy page) is
        // a misconfiguration, never "missing": the marker requires the
        // store's own `<Code>NoSuchKey</Code>`.
        let bare_404 = s3_err_msg("download", "tip.bundle", 404, "");
        assert!(!is_not_found(&bare_404));
        let proxy_404 = s3_err_msg(
            "download",
            "tip.bundle",
            404,
            "<html><head><title>404 Not Found</title></head><body><h1>Not Found</h1></body></html>",
        );
        assert!(!is_not_found(&proxy_404));
        let legacy =
            anyhow::anyhow!("aws exit 1\nfatal error: An error occurred (404) when calling the HeadObject operation");
        assert!(!is_not_found(&legacy));
        // A 5xx on a key containing `NotFound` is unreachable, not missing.
        let slow_on_notfound_key = s3_err_msg(
            "download",
            "backup-NotFound-2026.sqlite.zst",
            503,
            "ServiceUnavailable",
        );
        assert!(!is_not_found(&slow_on_notfound_key));
        // A 5xx whose body echoes the store's NoSuchKey code is still a
        // failing store, never "missing".
        let key_code_on_503 = s3_err_msg("download", "tip.bundle", 503, "<Code>NoSuchKey</Code>");
        assert!(!is_not_found(&key_code_on_503));
        // Same for the other code words in key names on non-404 statuses.
        let denied = s3_err_msg("download", "NoSuchKey-manifest.json", 403, "AccessDenied");
        assert!(!is_not_found(&denied));
        let numeric_key_on_500 = s3_err_msg("download", "404.html", 500, "InternalError");
        assert!(!is_not_found(&numeric_key_on_500));
        let down = anyhow::anyhow!(
            "s3 download tip.bundle transport: error sending request for url (http://rustfs:9000/noite)"
        );
        assert!(!is_not_found(&down));
    }

    /// Body reads keep the request's own deadline: headers delivered, body
    /// stalled forever — the read fails at the bound instead of hanging the
    /// caller past it, and the error-body path degrades to the status alone.
    #[tokio::test]
    async fn body_read_keeps_its_deadline() {
        async fn stalled_body_stub(stall: bool) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind body stub");
            let endpoint = format!("http://{}", listener.local_addr().expect("stub addr"));
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let mut buf = vec![0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: 11\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(headers.as_bytes()).await;
                        if !stall {
                            let _ = sock.write_all(b"<Error/>ok!").await;
                        }
                    });
                }
            });
            endpoint
        }
        let bound = Duration::from_millis(300);
        // Stalled body: both readers give up at the bound. No request timeout
        // is set on purpose: the explicit bound alone must hold.
        let stalled = stalled_body_stub(true).await;
        let resp = http_client().get(&stalled).send().await.expect("headers");
        let started = std::time::Instant::now();
        let err = bounded_text(resp, bound, "probe body")
            .await
            .expect_err("stalled body must fail");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "read outlasted its bound: {err:#}"
        );
        assert!(
            format!("{err:#}").contains("probe body"),
            "the bound names its read: {err:#}"
        );
        let resp = http_client().get(&stalled).send().await.expect("headers");
        let started = std::time::Instant::now();
        assert_eq!(bounded_text_or_empty(resp, bound).await, "");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "error-body read outlasted its bound"
        );
        // Delivered body: the bound is invisible.
        let live = stalled_body_stub(false).await;
        let resp = http_client().get(&live).send().await.expect("headers");
        assert_eq!(
            bounded_text(resp, bound, "probe body")
                .await
                .expect("delivered body"),
            "<Error/>ok!"
        );
    }

    /// The bundled store layers a null delete marker over every key an
    /// unversioned delete removes (versioning suspended): the key list then
    /// reads empty while the markers — and the on-disk remnants — keep the
    /// prefix dirty. The wipe must delete versions too, or a disk-level
    /// check still finds the "emptied" prefix full.
    ///
    /// The stale marker below is the regression core: it exists before the
    /// wipe (a previous pass's residue), so only the `DeleteMarker` parse
    /// path can see and delete it. Without a distinct marker entry type the
    /// parse silently yields no markers and this test fails red.
    #[tokio::test]
    async fn wipe_removes_version_markers_not_just_keys() {
        let _serial = versions_test_lock().await;
        reset_versions_unsupported_for_tests();
        let (endpoint, live, markers, _history) = crate::testutil::spawn_versioned_s3_stub().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.s3_endpoint = endpoint;
        cfg.s3_bucket = "noite".into();
        let prefix = "envs/wipetest/feat/";
        for key in [
            "cells/a.ltx",
            "deploy/current.json",
            "wake/waker.json",
            "probe/cas-1",
            "drain/token.json",
        ] {
            live.lock()
                .unwrap()
                .insert(format!("{prefix}{key}"), "body".into());
        }
        live.lock()
            .unwrap()
            .insert("envs/wipetest/other.json".into(), "body".into());
        // A previous wipe's residue: no live key, only the null marker.
        markers
            .lock()
            .unwrap()
            .insert(format!("{prefix}stale/from-last-time.json"));
        s3_rm_prefix_verified(&cfg, "noite", prefix)
            .await
            .expect("wipe");
        // The key list the old verify trusted reads empty either way.
        let (objects, _) = s3_list_raw(&cfg, "noite", prefix, None)
            .await
            .expect("relist");
        assert!(objects.is_empty(), "keys remain: {}", objects.len());
        // The markers the old wipe never touched must be gone too.
        let versions = match list_versions_page(&cfg, "noite", prefix).await {
            Ok(versions) => versions,
            Err(_) => panic!("versions list failed"),
        };
        assert!(versions.is_empty(), "markers remain: {versions:?}");
        assert!(
            markers.lock().unwrap().is_empty(),
            "stub disk keeps markers"
        );
        assert!(
            live.lock()
                .unwrap()
                .keys()
                .all(|key| !key.starts_with(prefix)),
            "stub disk keeps objects"
        );
        assert_eq!(
            live.lock().unwrap().get("envs/wipetest/other.json"),
            Some(&"body".to_string()),
            "the decoy outside the prefix survives"
        );
    }
    /// Noncurrent versions on a versioning-enabled bucket carry real
    /// version ids: the wipe must never delete them (history survives), and
    /// it must still finish — the null-id filter keeps them out of the
    /// delete and verify steps, so the key listing stays the authority and
    /// the loop terminates on it.
    #[tokio::test]
    async fn wipe_leaves_non_null_versions_alone_but_finishes() {
        let _serial = versions_test_lock().await;
        reset_versions_unsupported_for_tests();
        let (endpoint, live, markers, history) = crate::testutil::spawn_versioned_s3_stub().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.s3_endpoint = endpoint;
        cfg.s3_bucket = "noite".into();
        let prefix = "envs/history/feat/";
        live.lock()
            .unwrap()
            .insert(format!("{prefix}deploy/current.json"), "body".into());
        history
            .lock()
            .unwrap()
            .insert(format!("{prefix}deploy/current.json"), "ver-abc123".into());
        history
            .lock()
            .unwrap()
            .insert("envs/history/other.json".into(), "ver-def456".into());
        // Both the plain and the verified wipe must finish with history
        // intact: the non-null ids never reach a delete.
        s3_rm_prefix(&cfg, "noite", prefix).await.expect("wipe");
        live.lock()
            .unwrap()
            .insert(format!("{prefix}deploy/current.json"), "body".into());
        s3_rm_prefix_verified(&cfg, "noite", prefix)
            .await
            .expect("verified wipe");
        let (objects, _) = s3_list_raw(&cfg, "noite", prefix, None)
            .await
            .expect("relist");
        assert!(objects.is_empty(), "keys remain: {}", objects.len());
        assert!(markers.lock().unwrap().is_empty(), "null markers remain");
        assert_eq!(
            history
                .lock()
                .unwrap()
                .get(&format!("{prefix}deploy/current.json")),
            Some(&"ver-abc123".to_string()),
            "noncurrent version under the prefix was deleted"
        );
        assert_eq!(
            history.lock().unwrap().get("envs/history/other.json"),
            Some(&"ver-def456".to_string()),
            "noncurrent version outside the prefix was deleted"
        );
    }

    /// A 403 on `?versions` (bad signature, clock skew, no
    /// `ListBucketVersions` permission) is a real failure, not "no versions
    /// support": the verified wipe fails loudly instead of trusting the key
    /// list, while the plain wipe warns and finishes on the keys.
    #[tokio::test]
    async fn versions_forbidden_fails_verified_but_not_plain() {
        let _serial = versions_test_lock().await;
        reset_versions_unsupported_for_tests();
        let (endpoint, _calls) = crate::testutil::spawn_versions_status_stub(
            "403 Forbidden",
            "<?xml version=\"1.0\"?><Error><Code>AccessDenied</Code><Message>denied</Message></Error>",
        )
        .await;
        let mut cfg = crate::config::config_for_tests();
        cfg.s3_endpoint = endpoint;
        cfg.s3_bucket = "noite".into();
        s3_rm_prefix(&cfg, "noite", "envs/forbidden/feat/")
            .await
            .expect("plain wipe warns and finishes");
        let err = s3_rm_prefix_verified(&cfg, "noite", "envs/forbidden/feat/")
            .await
            .expect_err("verified wipe must fail on a 403 versions list");
        assert!(
            format!("{err:#}").contains("403"),
            "the failure names the refusal: {err:#}"
        );
        reset_versions_unsupported_for_tests();
    }

    /// An ordinary purge whose versioned delete is refused (Object Lock,
    /// creds without `DeleteObjectVersion`) must keep deleting key pages:
    /// returning after the first failure would stop a >1000-key wipe after
    /// one page while reporting success, leaving tenant data behind.
    #[tokio::test]
    async fn plain_wipe_keeps_paging_when_versioned_deletes_are_refused() {
        let _serial = versions_test_lock().await;
        reset_versions_unsupported_for_tests();
        let (endpoint, live, _markers, _history) = crate::testutil::spawn_versioned_s3_stub().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.s3_endpoint = endpoint;
        cfg.s3_bucket = "noite".into();
        let prefix = "fleets/bigapp/";
        {
            let mut live = live.lock().unwrap();
            for index in 0..1500 {
                live.insert(format!("{prefix}k{index:04}"), "body".into());
            }
            // Sorts after every `k…` key: outside the first 1000-key page.
            live.insert(format!("{prefix}locked/held.json"), "body".into());
        }
        s3_rm_prefix(&cfg, "noite", prefix)
            .await
            .expect("plain wipe");
        let remaining: Vec<String> = live
            .lock()
            .unwrap()
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect();
        assert!(remaining.is_empty(), "live keys left behind: {remaining:?}");
        reset_versions_unsupported_for_tests();
    }

    /// A 501/`NotImplemented` `?versions` (R2) is cached per process: the
    /// first wipe pays the one listing, later wipes (and verifies) never
    /// re-fetch — no retry backoff on every pass.
    #[tokio::test]
    async fn versions_not_implemented_is_cached_per_process() {
        let _serial = versions_test_lock().await;
        reset_versions_unsupported_for_tests();
        let (endpoint, calls) = crate::testutil::spawn_versions_status_stub(
            "501 Not Implemented",
            "<?xml version=\"1.0\"?><Error><Code>NotImplemented</Code><Message>no versions</Message></Error>",
        )
        .await;
        let mut cfg = crate::config::config_for_tests();
        cfg.s3_endpoint = endpoint;
        cfg.s3_bucket = "noite".into();
        s3_rm_prefix_verified(&cfg, "noite", "envs/r2/feat/")
            .await
            .expect("unsupported versions degrade to the key list");
        let first = *calls.lock().unwrap();
        assert_eq!(first, 1, "one versions call, not retries: {first}");
        s3_rm_prefix_verified(&cfg, "noite", "envs/r2/feat/")
            .await
            .expect("cached unsupported still degrades");
        s3_rm_prefix(&cfg, "noite", "envs/r2/feat/")
            .await
            .expect("plain wipe uses the cache too");
        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "cached: no further versions calls"
        );
        reset_versions_unsupported_for_tests();
    }
    /// Interleaved RustFS-shaped `ListVersionsResult` (`Version` and
    /// `DeleteMarker` mixed, `IsLatest` first): both shapes must parse, or the
    /// wipe's second pass silently sees an empty prefix over live markers.
    #[test]
    fn versions_xml_parses_markers_mixed_with_versions() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListVersionsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<Name>noite</Name><Prefix>envs/wipetest/feat/</Prefix>
<IsTruncated>false</IsTruncated>
<DeleteMarker><IsLatest>true</IsLatest><Key>envs/wipetest/feat/stale.json</Key><VersionId>null</VersionId></DeleteMarker>
<Version><IsLatest>true</IsLatest><Key>envs/wipetest/feat/live.json</Key><VersionId>null</VersionId></Version>
<DeleteMarker><IsLatest>true</IsLatest><Key>envs/wipetest/feat/other.json</Key><VersionId>null</VersionId></DeleteMarker>
</ListVersionsResult>"#;
        let parsed: VersionsResponse =
            instant_xml::from_str(xml).expect("interleaved versions must parse");
        assert_eq!(parsed.versions.len(), 1, "one live version");
        assert_eq!(parsed.markers.len(), 2, "both markers");
        assert_eq!(parsed.versions[0].key, "envs/wipetest/feat/live.json");
        // The no-namespace fallback parses the same shapes.
        let bare = xml.replace(" xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"", "");
        let parsed: VersionsResponseNoNs =
            instant_xml::from_str(&bare).expect("bare versions must parse");
        assert_eq!(parsed.versions.len(), 1, "bare live versions");
        assert_eq!(parsed.markers.len(), 2, "bare markers");
    }
}
