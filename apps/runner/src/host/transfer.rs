//! Cross-endpoint S3 transfer primitives (stack spec §7 per-app move).
//!
//! The source store is the runner's own bucket (root credentials, the
//! endpoint the runner already serves). The destination is an operator
//! endpoint/bucket/prefix with credentials supplied out of band
//! (`NOITE_TRANSFER_DEST_*`). Both sides sign with the same native client
//! (`rusty-s3` + one pooled `reqwest`), so an object is streamed from source
//! to a local spool, hashed, uploaded with its real metadata headers, and
//! read back from the destination to prove size, SHA-256 and every preserved
//! header (`content-type`, the standard content headers, every `x-amz-meta-*`)
//! survived.
//!
//! Never a bare `aws s3 cp`: the metadata headers are part of the request's
//! signed headers and are verified after the write. A mismatch is a typed
//! error — callers abort the export instead of reporting a copy that lost
//! the Cello R2 record.

use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use futures::StreamExt as _;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;

/// Most header/metadata bytes one object may carry through the copy. S3 caps
/// user metadata at 2 KiB; this leaves room for the standard headers.
pub(crate) const MAX_HEADER_VALUE_BYTES: usize = 8 * 1024;
/// Header names the copy carries. The Cello object record lives in
/// `content-type` plus `x-amz-meta-*`; the rest are standard object metadata
/// whose loss would change the object's meaning.
const HEADER_NAMES: &[&str] = &[
    "content-type",
    "content-encoding",
    "content-language",
    "content-disposition",
    "cache-control",
];
/// How long a signed request URL is valid. A presigned URL covers request
/// start, not transfer duration; an hour is far past any object here.
const SIGN_TTL: Duration = Duration::from_secs(3600);
/// One listing page's body cap: 1000 S3 keys fit comfortably; anything past
/// this is a broken store, not a page.
const MAX_LIST_BODY: usize = 16 * 1024 * 1024;
/// One presigned PUT carries at most 5 GiB; larger objects need multipart,
/// which this slice does not implement. Refuse them as a typed failure
/// instead of letting the store answer a 500.
const MAX_PUT_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Signed transfer requests never follow redirects: a presigned URL's
/// authority is the configured store, so a 3xx from the store or a proxy in
/// front of it must surface as a typed store failure instead of replaying the
/// signature to another origin. Everything else (pooling, timeouts chosen per
/// request, streaming bodies) matches the shared S3 client.
static TRANSFER_CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client")
});

fn transfer_client() -> &'static reqwest::Client {
    &TRANSFER_CLIENT
}

/// One S3 endpoint + bucket + region.
#[derive(Debug, Clone)]
pub struct Store {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    /// A per-store client that pins one hostname to an address resolved
    /// once. The artifact import resolves its source host before any request
    /// and connects only there, so a second DNS answer cannot redirect a
    /// signed request to another address. `None` keeps the shared client's
    /// DNS.
    client: Option<std::sync::Arc<reqwest::Client>>,
}

impl Store {
    pub fn new(
        endpoint: impl Into<String>,
        bucket: impl Into<String>,
        region: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            bucket: bucket.into(),
            region: region.into(),
            client: None,
        }
    }

    /// A store whose requests for `host` connect to `addr` (DNS pinned once).
    /// `None` when the client cannot be built; callers must fail instead of
    /// falling back to unpinned DNS.
    pub fn pinned(
        endpoint: impl Into<String>,
        bucket: impl Into<String>,
        region: impl Into<String>,
        host: &str,
        addr: std::net::SocketAddr,
    ) -> Option<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .resolve(host, addr)
            .build()
            .ok()?;
        Some(Self {
            endpoint: endpoint.into(),
            bucket: bucket.into(),
            region: region.into(),
            client: Some(std::sync::Arc::new(client)),
        })
    }

    /// Fill in the bucket/region after an endpoint was resolved/pinned
    /// before its request parameters were validated. Keeps the pinned
    /// client; never touches DNS.
    pub fn with_bucket_region(
        mut self,
        bucket: impl Into<String>,
        region: impl Into<String>,
    ) -> Self {
        self.bucket = bucket.into();
        self.region = region.into();
        self
    }

    fn client(&self) -> &reqwest::Client {
        self.client.as_deref().unwrap_or_else(|| transfer_client())
    }
}

/// SigV4 credentials for one side.
#[derive(Clone)]
pub struct Keys {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keys")
            .field("access_key_id", &"[redacted]")
            .field("secret_access_key", &"[redacted]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

impl Keys {
    pub fn runner(cfg: &crate::config::Config) -> Self {
        Self {
            access_key_id: cfg.aws_access_key_id.clone(),
            secret_access_key: cfg.aws_secret_access_key.clone(),
            session_token: None,
        }
    }
}

/// One listed object.
#[derive(Debug, Clone)]
pub struct Listed {
    pub key: String,
}

/// One object read back: its size, digest, and the headers the copy keeps.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub size: u64,
    pub sha256: String,
    pub headers: Vec<(String, String)>,
}

/// Typed transfer failure. The service maps the variants to stable API codes;
/// the store variants never carry a URL (a presigned URL is a credential).
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("store {op} failed with status {status}")]
    Store { op: &'static str, status: u16 },
    #[error("store transport failed during {op}")]
    Transport { op: &'static str },
    #[error("source object {key} is missing")]
    MissingSource { key: String },
    #[error("object {key} size mismatch: expected {expected}, got {actual}")]
    SizeMismatch {
        key: String,
        expected: u64,
        actual: u64,
    },
    #[error("object {key} sha256 mismatch: expected {expected}, got {actual}")]
    Sha256Mismatch {
        key: String,
        expected: String,
        actual: String,
    },
    #[error("object {key} metadata mismatch: {detail}")]
    MetadataMismatch { key: String, detail: String },
    #[error("object {key} metadata cannot be represented: {detail}")]
    MetadataInvalid { key: String, detail: String },
    #[error("object {key} is {size} bytes; the transfer export supports at most 5 GiB per object")]
    TooLarge { key: String, size: u64 },
    /// A bounded read (manifest, project record, owner record) saw a body
    /// larger than the caller allowed. Refused before the buffer grows past
    /// the limit, and before an announced Content-Length is read at all.
    #[error("object {key} exceeds the {limit}-byte read limit")]
    ReadLimit { key: String, limit: u64 },
    #[error("listing {prefix} failed: {detail}")]
    Listing { prefix: String, detail: String },
    #[error("scratch bucket versioning is not provably disabled: {detail}")]
    Versioned { detail: String },
    #[error("local transfer spool failed: {detail}")]
    Spool { detail: String },
}

impl TransferError {
    /// Whether the failure is a data mismatch (the export must abort) rather
    /// than a transport problem. Every variant here aborts; the accessor
    /// exists so the service can choose a stable API code without matching
    /// each call site's context.
    pub fn code(&self) -> &'static str {
        match self {
            Self::SizeMismatch { .. } => "transfer_size_mismatch",
            Self::Sha256Mismatch { .. } => "transfer_hash_mismatch",
            Self::MetadataMismatch { .. } | Self::MetadataInvalid { .. } => {
                "transfer_metadata_mismatch"
            }
            Self::TooLarge { .. } | Self::ReadLimit { .. } => "transfer_object_too_large",
            Self::MissingSource { .. } => "transfer_source_object_missing",
            Self::Store { .. } | Self::Transport { .. } | Self::Spool { .. } => {
                "transfer_store_failed"
            }
            Self::Listing { .. } => "transfer_listing_failed",
            Self::Versioned { .. } => "transfer_scratch_versioned",
        }
    }

    /// The operator-facing message. Store internals stay in the runner log.
    pub fn message(&self) -> String {
        match self {
            Self::Store { op, status } => format!("object store {op} failed (status {status})"),
            Self::Transport { op } => format!("object store unreachable during {op}"),
            Self::MissingSource { key } => format!("source object is missing: {key}"),
            Self::SizeMismatch {
                key,
                expected,
                actual,
            } => format!("object {key} size mismatch: expected {expected}, got {actual}"),
            Self::Sha256Mismatch {
                key,
                expected,
                actual,
            } => format!("object {key} sha256 mismatch: expected {expected}, got {actual}"),
            Self::MetadataMismatch { key, detail } => {
                format!("object {key} metadata mismatch: {detail}")
            }
            Self::MetadataInvalid { key, detail } => {
                format!("object {key} metadata cannot be represented: {detail}")
            }
            Self::TooLarge { key, size } => format!(
                "object {key} is {size} bytes; the transfer export supports at most 5 GiB per object"
            ),
            Self::ReadLimit { key, limit } => {
                format!("object {key} exceeds the {limit}-byte read limit")
            }
            Self::Listing { prefix, detail } => format!("listing {prefix} failed: {detail}"),
            Self::Versioned { detail } => {
                format!("scratch bucket versioning is not provably disabled: {detail}")
            }
            Self::Spool { detail } => format!("local transfer spool failed: {detail}"),
        }
    }
}

fn handle(store: &Store, keys: &Keys) -> Result<(Bucket, Credentials), TransferError> {
    let endpoint: reqwest::Url = store
        .endpoint
        .parse()
        .map_err(|_| TransferError::Transport { op: "endpoint" })?;
    let bucket = Bucket::new(
        endpoint,
        UrlStyle::Path,
        store.bucket.clone(),
        store.region.clone(),
    )
    .map_err(|_| TransferError::Transport { op: "endpoint" })?;
    let creds = match &keys.session_token {
        Some(token) => Credentials::new_with_token(
            keys.access_key_id.clone(),
            keys.secret_access_key.clone(),
            token.clone(),
        ),
        None => Credentials::new(keys.access_key_id.clone(), keys.secret_access_key.clone()),
    };
    Ok((bucket, creds))
}

fn status_error(op: &'static str, resp: reqwest::Response) -> TransferError {
    let status = resp.status().as_u16();
    // Never read a non-success body: the typed op/status is the diagnostic a
    // caller needs, the body is unbounded, and both a proxy and a store can
    // echo the caller-controlled request URI (a presigned URL is a
    // credential). Dropping the response closes it without draining it.
    if (300..400).contains(&status) {
        tracing::warn!(
            op,
            status,
            "transfer store answered a redirect; it is not followed"
        );
    } else {
        tracing::debug!(op, status, "transfer store refused");
    }
    TransferError::Store { op, status }
}

/// Read one listing page without ever requesting more than `limit` bytes of
/// buffer (the allocator may round): a declared Content-Length is refused
/// before any body byte, and a chunked or undeclared page is rejected as soon
/// as it crosses the cap. Never decode or parse a truncated XML page.
async fn read_list_page(
    prefix: &str,
    resp: reqwest::Response,
    limit: usize,
) -> Result<String, TransferError> {
    let too_large = || TransferError::Listing {
        prefix: prefix.to_string(),
        detail: "listing page is larger than the runner accepts".into(),
    };
    let announced = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if announced.is_some_and(|length| length > limit as u64) {
        return Err(too_large());
    }
    // One allocation sized from the declared page; a chunked page grows from
    // a small buffer. Never reserve past the cap.
    let capacity = announced
        .map(|length| length.min(limit as u64) as usize)
        .unwrap_or(0)
        .max(16 * 1024)
        .min(limit);
    let mut body = Vec::with_capacity(capacity);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| transport("list", e))?;
        let required = body.len().saturating_add(chunk.len());
        if required > limit {
            return Err(too_large());
        }
        if required > body.capacity() {
            // Grow explicitly instead of letting `extend_from_slice` grow
            // geometrically: the request is clamped to the cap, so a chunked
            // page never reserves past `limit` at the Vec level.
            let target = body.capacity().saturating_mul(2).max(required).min(limit);
            body.reserve_exact(target - body.len());
        }
        body.extend_from_slice(&chunk);
    }
    // The XML parser borrows the page; move the buffer instead of copying it.
    String::from_utf8(body).map_err(|_| TransferError::Listing {
        prefix: prefix.to_string(),
        detail: "listing is not UTF-8".into(),
    })
}

fn transport(op: &'static str, error: reqwest::Error) -> TransferError {
    // `without_url` keeps a presigned URL (a bearer-like signature) out of
    // the log; the operation is what an operator needs to triage.
    tracing::warn!(op, error = %error.without_url(), "transfer store request failed");
    TransferError::Transport { op }
}

/// Every object under `prefix`, paged until the store stops truncating.
pub async fn list(store: &Store, keys: &Keys, prefix: &str) -> Result<Vec<Listed>, TransferError> {
    let (bucket, creds) = handle(store, keys)?;
    let mut out = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let mut action = bucket.list_objects_v2(Some(&creds));
        action.with_prefix(prefix.to_string());
        action.with_max_keys(1000);
        if let Some(token) = token.as_deref() {
            action.with_continuation_token(token.to_string());
        }
        let url = action.sign(SIGN_TTL);
        let resp = store
            .client()
            .get(url)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| transport("list", e))?;
        if !resp.status().is_success() {
            return Err(status_error("list", resp));
        }
        let text = read_list_page(prefix, resp, MAX_LIST_BODY).await?;
        let mut parsed = rusty_s3::actions::ListObjectsV2::parse_response(&text).map_err(|_| {
            TransferError::Listing {
                prefix: prefix.to_string(),
                detail: "listing XML did not parse".into(),
            }
        })?;
        for object in std::mem::take(&mut parsed.contents) {
            out.push(Listed { key: object.key });
        }
        token = parsed.next_continuation_token;
        if token.is_none() {
            break;
        }
    }
    Ok(out)
}

/// Bucket versioning state read from the store's authenticated
/// `?versioning` subresource. `Never` means the bucket never enabled
/// versioning (S3 omits `Status`); `Enabled`/`Suspended` both keep history
/// behind deletes, so cleanup cannot claim erasure. `Unknown` is every shape
/// that is not exactly a versioning document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BucketVersioning {
    Never,
    Enabled,
    Suspended,
    Unknown,
}

/// A bounded versioning probe body: the document is a few hundred bytes;
/// anything past this is not evidence.
const MAX_VERSIONING_BODY: usize = 64 * 1024;

/// Parse a `GET ?versioning` response. Deliberately strict: only the S3
/// `VersioningConfiguration` document is accepted, a missing `Status` means
/// the bucket never enabled versioning, and anything else (an error page, a
/// different root, a second status, an unreadable body) is `Unknown` — never
/// silently treated as unversioned.
pub(crate) fn parse_bucket_versioning(body: &str) -> BucketVersioning {
    let body = body.trim();
    let body = match body.strip_prefix("<?xml") {
        Some(rest) => match rest.split_once("?>") {
            Some((_, rest)) => rest.trim(),
            None => return BucketVersioning::Unknown,
        },
        None => body,
    };
    let Some(rest) = body.strip_prefix("<VersioningConfiguration") else {
        return BucketVersioning::Unknown;
    };
    let Some(open_end) = rest.find('>') else {
        return BucketVersioning::Unknown;
    };
    let self_closing = rest[..open_end].trim_end().ends_with('/');
    let tail = &rest[open_end + 1..];
    if self_closing {
        // The whole document is the empty root element.
        return if tail.is_empty() {
            BucketVersioning::Never
        } else {
            BucketVersioning::Unknown
        };
    }
    let Some(inner) = tail.strip_suffix("</VersioningConfiguration>") else {
        return BucketVersioning::Unknown;
    };
    let inner = inner.trim();
    if inner.is_empty() {
        return BucketVersioning::Never;
    }
    let Some(status) = inner
        .strip_prefix("<Status>")
        .and_then(|rest| rest.strip_suffix("</Status>"))
    else {
        return BucketVersioning::Unknown;
    };
    match status.trim() {
        "Enabled" => BucketVersioning::Enabled,
        "Suspended" => BucketVersioning::Suspended,
        _ => BucketVersioning::Unknown,
    }
}

/// Prove a scratch bucket has no version history before the D1 verifier
/// writes or deletes anything under its prefix. The probe is a signed GET of
/// the bucket's `?versioning` subresource, so it needs bucket-level
/// permission but no key material in a URL; `Enabled`, `Suspended` and any
/// unrecognised answer refuse.
pub async fn require_unversioned(store: &Store, keys: &Keys) -> Result<(), TransferError> {
    let (bucket, creds) = handle(store, keys)?;
    // A GET on the bucket root with the `versioning` subresource. The
    // object key is empty so the signed path is the bucket itself.
    let mut action = bucket.get_object(Some(&creds), "");
    action.query_mut().insert("versioning", "");
    let url = action.sign(SIGN_TTL);
    let resp = store
        .client()
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| transport("versioning", e))?;
    if !resp.status().is_success() {
        return Err(status_error("versioning", resp));
    }
    if resp
        .content_length()
        .is_some_and(|length| length > MAX_VERSIONING_BODY as u64)
    {
        return Err(TransferError::Versioned {
            detail: "the versioning response is larger than the runner accepts".into(),
        });
    }
    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| transport("versioning", e))?;
        if body.len().saturating_add(chunk.len()) > MAX_VERSIONING_BODY {
            return Err(TransferError::Versioned {
                detail: "the versioning response is larger than the runner accepts".into(),
            });
        }
        body.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(body).map_err(|_| TransferError::Versioned {
        detail: "the versioning response is not UTF-8".into(),
    })?;
    match parse_bucket_versioning(&text) {
        BucketVersioning::Never => Ok(()),
        BucketVersioning::Enabled => Err(TransferError::Versioned {
            detail: "the scratch bucket has versioning Enabled; deleted keys would remain as                      versions behind delete markers"
                .into(),
        }),
        BucketVersioning::Suspended => Err(TransferError::Versioned {
            detail: "the scratch bucket has versioning Suspended; earlier versions would survive                      the prefix deletion"
                .into(),
        }),
        BucketVersioning::Unknown => Err(TransferError::Versioned {
            detail: "the store did not answer a VersioningConfiguration document; refusing to                      assume the bucket has no history"
                .into(),
        }),
    }
}

/// Header value names the copy keeps from a source response: the standard
/// object metadata plus every `x-amz-meta-*` entry.
pub fn keeps_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    HEADER_NAMES.contains(&name.as_str()) || name.starts_with("x-amz-meta-")
}

/// Read a response's kept headers into a lowercase, sorted list. A value
/// that is not a visible ASCII/UTF-8 string cannot be re-sent; refusing it
/// is safer than silently dropping it.
fn kept_headers(
    key: &str,
    headers: &reqwest::header::HeaderMap,
) -> Result<Vec<(String, String)>, TransferError> {
    let mut out = Vec::new();
    for (name, value) in headers {
        let name = name.as_str().to_ascii_lowercase();
        if !keeps_header(&name) {
            continue;
        }
        let value = value.to_str().map_err(|_| TransferError::MetadataInvalid {
            key: key.to_string(),
            detail: format!("{name} is not a valid header value"),
        })?;
        if value.len() > MAX_HEADER_VALUE_BYTES {
            return Err(TransferError::MetadataInvalid {
                key: key.to_string(),
                detail: format!("{name} is too large"),
            });
        }
        out.push((name, value.to_string()));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub async fn sha256_file(path: &Path) -> Result<String, TransferError> {
    use tokio::io::AsyncReadExt as _;
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|_| TransferError::Spool {
            detail: "cannot open a local spool file".into(),
        })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .await
            .map_err(|_| TransferError::Spool {
                detail: "cannot read a local spool file".into(),
            })?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// A signed GET for one object, with the store's failure mapped before any
/// body is consumed.
async fn get_response(
    store: &Store,
    keys: &Keys,
    key: &str,
) -> Result<reqwest::Response, TransferError> {
    let (bucket, creds) = handle(store, keys)?;
    let url = bucket.get_object(Some(&creds), key).sign(SIGN_TTL);
    let resp = store
        .client()
        .get(url)
        .timeout(Duration::from_secs(1800))
        .send()
        .await
        .map_err(|e| transport("get", e))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        // Drain nothing: a missing source object is an abort, not a retry.
        return Err(TransferError::MissingSource {
            key: key.to_string(),
        });
    }
    if !resp.status().is_success() {
        return Err(status_error("get", resp));
    }
    Ok(resp)
}

/// Stream one source object to `dest` while hashing it; returns the digest,
/// size, and kept metadata headers. `limit` bounds the number of bytes
/// written, so a store that keeps sending past the caller's expected size is
/// refused instead of filling the work volume.
async fn fetch_to_file_inner(
    store: &Store,
    keys: &Keys,
    key: &str,
    dest: &Path,
    limit: u64,
) -> Result<Fetched, TransferError> {
    let resp = get_response(store, keys, key).await?;
    let headers = kept_headers(key, resp.headers())?;
    let announced = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if let Some(announced) = announced {
        if announced > limit {
            return Err(TransferError::ReadLimit {
                key: key.to_string(),
                limit,
            });
        }
    }
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|_| TransferError::Spool {
            detail: "cannot create a local spool file".into(),
        })?;
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| transport("get", e))?;
        size = size.saturating_add(chunk.len() as u64);
        if size > limit {
            return Err(TransferError::ReadLimit {
                key: key.to_string(),
                limit,
            });
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|_| TransferError::Spool {
                detail: "cannot write a local spool file".into(),
            })?;
    }
    file.flush().await.map_err(|_| TransferError::Spool {
        detail: "cannot flush a local spool file".into(),
    })?;
    if let Some(announced) = announced {
        if announced != size {
            return Err(TransferError::SizeMismatch {
                key: key.to_string(),
                expected: announced,
                actual: size,
            });
        }
    }
    Ok(Fetched {
        size,
        sha256: hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        headers,
    })
}

/// Stream one source object to `dest` while hashing it; returns the digest,
/// size, and kept metadata headers.
pub async fn fetch_to_file(
    store: &Store,
    keys: &Keys,
    key: &str,
    dest: &Path,
) -> Result<Fetched, TransferError> {
    fetch_to_file_inner(store, keys, key, dest, u64::MAX).await
}

/// Stream one source object to `dest`, refusing to write more than `limit`
/// bytes. Used when the expected size is already known from a manifest: a
/// store that streams past it cannot fill the work volume before the digest
/// comparison runs.
pub(crate) async fn fetch_to_file_bounded(
    store: &Store,
    keys: &Keys,
    key: &str,
    dest: &Path,
    limit: u64,
) -> Result<Fetched, TransferError> {
    fetch_to_file_inner(store, keys, key, dest, limit).await
}

/// Read one small object into memory with a hard byte cap, computing the
/// digest and collecting the kept headers as it streams. The cap is raised to
/// the caller before a buffer grows past it, and an announced Content-Length
/// over the cap is refused without reading the body. Used for the manifest,
/// project record and blank owner records: everything else is spooled.
pub async fn fetch_bounded(
    store: &Store,
    keys: &Keys,
    key: &str,
    limit: usize,
) -> Result<(Vec<u8>, Fetched), TransferError> {
    let resp = get_response(store, keys, key).await?;
    let headers = kept_headers(key, resp.headers())?;
    let announced = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
    if let Some(announced) = announced {
        if announced > limit_u64 {
            return Err(TransferError::ReadLimit {
                key: key.to_string(),
                limit: limit_u64,
            });
        }
    }
    let capacity = announced
        .and_then(|announced| usize::try_from(announced).ok())
        .unwrap_or(0)
        .min(limit);
    let mut body: Vec<u8> = Vec::with_capacity(capacity);
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| transport("get", e))?;
        size = size.saturating_add(chunk.len() as u64);
        if size > limit_u64 {
            return Err(TransferError::ReadLimit {
                key: key.to_string(),
                limit: limit_u64,
            });
        }
        hasher.update(&chunk);
        body.extend_from_slice(&chunk);
    }
    if let Some(announced) = announced {
        if announced != size {
            return Err(TransferError::SizeMismatch {
                key: key.to_string(),
                expected: announced,
                actual: size,
            });
        }
    }
    Ok((
        body,
        Fetched {
            size,
            sha256: hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            headers,
        },
    ))
}

/// Upload one spooled object with its metadata headers, signed together with
/// the request so the store stores exactly what was signed.
pub async fn put_file(
    store: &Store,
    keys: &Keys,
    key: &str,
    path: &Path,
    size: u64,
    headers: &[(String, String)],
) -> Result<(), TransferError> {
    if size > MAX_PUT_BYTES {
        return Err(TransferError::TooLarge {
            key: key.to_string(),
            size,
        });
    }
    let (bucket, creds) = handle(store, keys)?;
    let mut action = bucket.put_object(Some(&creds), key);
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("authorization")
        {
            return Err(TransferError::MetadataInvalid {
                key: key.to_string(),
                detail: format!("{name} is not transferable metadata"),
            });
        }
        action.headers_mut().insert(name.clone(), value.clone());
    }
    let url = action.sign(SIGN_TTL);
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| TransferError::Spool {
            detail: "cannot open the spool file to upload".into(),
        })?;
    let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file));
    let mut request = store
        .client()
        .put(url)
        .timeout(Duration::from_secs(1800))
        .header(reqwest::header::CONTENT_LENGTH, size)
        .body(body);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let resp = request.send().await.map_err(|e| transport("put", e))?;
    if !resp.status().is_success() {
        return Err(status_error("put", resp));
    }
    Ok(())
}

/// The lowercase name/value map the manifest records and `verify` compares.
pub fn header_map(headers: &[(String, String)]) -> std::collections::BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect()
}

/// Read the destination object back and prove it is byte-identical (size +
/// SHA-256) and that every preserved header (`content-type`, the standard
/// content headers and `x-amz-meta-*`) survived. Fails closed on every
/// difference.
pub async fn verify(
    store: &Store,
    keys: &Keys,
    key: &str,
    expected: &Fetched,
) -> Result<(), TransferError> {
    let (bucket, creds) = handle(store, keys)?;
    let url = bucket.get_object(Some(&creds), key).sign(SIGN_TTL);
    let resp = store
        .client()
        .get(url)
        .timeout(Duration::from_secs(1800))
        .send()
        .await
        .map_err(|e| transport("verify", e))?;
    if !resp.status().is_success() {
        return Err(status_error("verify", resp));
    }
    let got_headers = kept_headers(key, resp.headers())?;
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| transport("verify", e))?;
        size = size.saturating_add(chunk.len() as u64);
        hasher.update(&chunk);
    }
    if size != expected.size {
        return Err(TransferError::SizeMismatch {
            key: key.to_string(),
            expected: expected.size,
            actual: size,
        });
    }
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != expected.sha256 {
        return Err(TransferError::Sha256Mismatch {
            key: key.to_string(),
            expected: expected.sha256.clone(),
            actual,
        });
    }
    let want = header_map(&expected.headers);
    let got = header_map(&got_headers);
    for (name, value) in &want {
        match got.get(name) {
            Some(actual) if actual == value => {}
            Some(actual) => {
                return Err(TransferError::MetadataMismatch {
                    key: key.to_string(),
                    detail: format!("{name}: expected {value:?}, got {actual:?}"),
                });
            }
            None => {
                return Err(TransferError::MetadataMismatch {
                    key: key.to_string(),
                    detail: format!("{name} is missing"),
                });
            }
        }
    }
    for name in got.keys() {
        if name.starts_with("x-amz-meta-") && !want.contains_key(name) {
            return Err(TransferError::MetadataMismatch {
                key: key.to_string(),
                detail: format!("unexpected metadata {name}"),
            });
        }
    }
    Ok(())
}

/// Write one generated object (manifest, project record, D1 dump, bundle,
/// blank owner record): spool the bytes, upload with the given headers, and
/// verify. Returns the digest/size for the manifest.
pub async fn put_bytes(
    store: &Store,
    keys: &Keys,
    key: &str,
    bytes: &[u8],
    headers: &[(String, String)],
    spool: &Path,
) -> Result<Fetched, TransferError> {
    tokio::fs::write(spool, bytes)
        .await
        .map_err(|_| TransferError::Spool {
            detail: "cannot write a generated object".into(),
        })?;
    let expected = Fetched {
        size: bytes.len() as u64,
        sha256: sha256_hex(bytes),
        headers: headers.to_vec(),
    };
    put_file(store, keys, key, spool, expected.size, headers).await?;
    verify(store, keys, key, &expected).await?;
    Ok(expected)
}

/// Guess a safe suffix for a spool file, so a file the runner writes never
/// inherits another operation's name.
pub fn spool_path(root: &Path, name: &str) -> std::path::PathBuf {
    root.join(format!("{}-{}", crate::models::new_id(), name))
}

/// Any `Context` chain from the local filesystem keeps the operator-facing
/// message short; this only exists so call sites can share the mapping.
pub fn spool_error(error: anyhow::Error) -> TransferError {
    TransferError::Spool {
        detail: format!("{error:#}"),
    }
}

/// A URL's origin for equality checks (`scheme://host[:port]`), with no
/// userinfo, query, fragment, or trailing slash.
pub fn origin(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let mut origin = format!("{}://{}", url.scheme(), url.host_str()?);
    if let Some(port) = url.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Some(origin)
}

/// Compare a caller's endpoint with the configured one, ignoring a trailing
/// slash and case in scheme/host.
pub fn endpoint_matches(configured: &str, requested: &str) -> bool {
    match (origin(configured), origin(requested)) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
        _ => false,
    }
}

/// Assert a local file exists and is readable, with its size. Used before a
/// D1 dump is hashed/uploaded so a missing export is a typed failure.
pub async fn file_size(path: &Path) -> Result<u64, TransferError> {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.len())
        .with_context(|| "read a local transfer file")
        .map_err(spool_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_comparison_ignores_trailing_slash_and_case() {
        assert!(endpoint_matches(
            "http://127.0.0.1:9000",
            "HTTP://127.0.0.1:9000/"
        ));
        assert!(!endpoint_matches(
            "http://127.0.0.1:9000",
            "http://127.0.0.1:9001"
        ));
        assert!(!endpoint_matches(
            "http://127.0.0.1:9000",
            "http://user:pw@127.0.0.1:9000"
        ));
    }

    #[tokio::test]
    async fn verify_rejects_a_corrupted_destination_body() {
        let (endpoint, objects) = crate::testutil::spawn_stateful_s3_stub().await;
        let store = Store::new(endpoint, "noite", "us-east-1");
        let keys = Keys {
            access_key_id: "key".into(),
            secret_access_key: "secret".into(),
            session_token: None,
        };
        let dir = crate::testutil::TempDir::new("noite-transfer-verify");
        let path = dir.path().join("object.bin");
        tokio::fs::write(&path, b"original").await.unwrap();
        let headers = vec![
            (
                "content-type".to_string(),
                "application/octet-stream".to_string(),
            ),
            ("x-amz-meta-owner".to_string(), "cello".to_string()),
        ];
        put_file(&store, &keys, "k/object.bin", &path, 8, &headers)
            .await
            .unwrap();
        let expected = Fetched {
            size: 8,
            sha256: sha256_hex(b"original"),
            headers,
        };
        verify(&store, &keys, "k/object.bin", &expected)
            .await
            .unwrap();
        // Corrupt the stored body behind the copy's back.
        objects
            .lock()
            .unwrap()
            .insert("k/object.bin".to_string(), "tampered".to_string());
        let error = verify(&store, &keys, "k/object.bin", &expected)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "transfer_hash_mismatch");
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::AsyncReadExt as _;

    fn test_keys() -> Keys {
        Keys {
            access_key_id: "key".into(),
            secret_access_key: "secret".into(),
            session_token: None,
        }
    }

    /// Bind a local HTTP/1.1 fixture: `handler` serves every accepted
    /// connection. Transfer fixtures stay protocol-level so redirects,
    /// chunking and error bodies are exactly what the runner sees.
    async fn spawn_fixture<F, Fut>(handler: F) -> String
    where
        F: Fn(tokio::net::TcpStream) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind transfer fixture");
        let addr = listener.local_addr().expect("fixture address");
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move { handler(sock).await });
            }
        });
        format!("http://{addr}")
    }

    async fn read_request_head(sock: &mut tokio::net::TcpStream) -> String {
        let mut head = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            let read = sock.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                break;
            }
            head.extend_from_slice(&chunk[..read]);
            if head.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    async fn respond(sock: &mut tokio::net::TcpStream, status: &str, headers: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(response.as_bytes()).await;
        let _ = sock.shutdown().await;
    }

    fn listing_xml(keys: &[&str], next: Option<&str>) -> String {
        let mut contents = String::new();
        for key in keys {
            contents.push_str(&format!(
                "<Contents><Key>{key}</Key>\
                 <LastModified>2026-01-01T00:00:00.000Z</LastModified>\
                 <ETag>\"etag\"</ETag><Size>1</Size>\
                 <StorageClass>STANDARD</StorageClass></Contents>"
            ));
        }
        let truncated = match next {
            Some(token) => format!(
                "<IsTruncated>true</IsTruncated><NextContinuationToken>{token}</NextContinuationToken>"
            ),
            None => "<IsTruncated>false</IsTruncated>".to_string(),
        };
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <Name>noite</Name><Prefix>cells/</Prefix><KeyCount>{}</KeyCount>\
             <MaxKeys>1000</MaxKeys>{truncated}{contents}</ListBucketResult>",
            keys.len()
        )
    }

    #[test]
    fn versioning_documents_are_read_strictly() {
        // Never enabled: S3 omits Status.
        assert_eq!(
            parse_bucket_versioning(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01\"/>"
            ),
            BucketVersioning::Never
        );
        assert_eq!(
            parse_bucket_versioning(
                "<VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01\">\
                 </VersioningConfiguration>"
            ),
            BucketVersioning::Never
        );
        assert_eq!(
            parse_bucket_versioning(
                "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>"
            ),
            BucketVersioning::Enabled
        );
        assert_eq!(
            parse_bucket_versioning(
                "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>"
            ),
            BucketVersioning::Suspended
        );
        // Unknown status, error page, wrong root, duplicate status and
        // unreadable mark-up are all Unknown, never "unversioned".
        for body in [
            "<VersioningConfiguration><Status>Starting</Status></VersioningConfiguration>",
            "<?xml version=\"1.0\"?><Error><Code>AccessDenied</Code></Error>",
            "<BucketVersioning><Status>Enabled</Status></BucketVersioning>",
            "<VersioningConfiguration><Status>Enabled</Status><Status>Enabled</Status></VersioningConfiguration>",
            "<VersioningConfiguration><Status>Enabled",
            "<VersioningConfiguration><Foo/></VersioningConfiguration>",
            "<VersioningConfiguration/>trailing",
            "",
        ] {
            assert_eq!(
                parse_bucket_versioning(body),
                BucketVersioning::Unknown,
                "{body:?}"
            );
        }
    }

    #[tokio::test]
    async fn unversioned_probe_is_signed_and_refuses_history() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let response = Arc::new(std::sync::Mutex::new(String::from(
            "<VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01\"/>",
        )));
        let endpoint = spawn_fixture({
            let requests = requests.clone();
            let response = response.clone();
            move |mut sock| {
                let requests = requests.clone();
                let response = response.clone();
                async move {
                    let head = read_request_head(&mut sock).await;
                    requests.lock().unwrap().push(head.clone());
                    let body = response.lock().unwrap().clone();
                    respond(
                        &mut sock,
                        "200 OK",
                        "Content-Type: application/xml\r\n",
                        &body,
                    )
                    .await;
                }
            }
        })
        .await;
        let store = Store::new(endpoint, "scratch", "us-east-1");

        require_unversioned(&store, &test_keys()).await.unwrap();
        {
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].contains("versioning"), "{}", requests[0]);
            assert!(
                requests[0].contains("X-Amz-Signature="),
                "the probe is signed with the scratch grant: {}",
                requests[0]
            );
        }

        for (body, needle) in [
            (
                "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>",
                "Enabled",
            ),
            (
                "<VersioningConfiguration><Status>Suspended</Status></VersioningConfiguration>",
                "Suspended",
            ),
            (
                "<Error><Code>NoSuchBucket</Code></Error>",
                "VersioningConfiguration",
            ),
        ] {
            *response.lock().unwrap() = body.to_string();
            let error = require_unversioned(&store, &test_keys())
                .await
                .expect_err("history is refused");
            assert_eq!(error.code(), "transfer_scratch_versioned");
            assert!(error.message().contains(needle), "{error}");
        }
    }

    #[tokio::test]
    async fn redirects_are_a_typed_store_failure_and_never_followed() {
        let followed = Arc::new(AtomicUsize::new(0));
        let target = spawn_fixture({
            let followed = Arc::clone(&followed);
            move |mut sock| {
                let followed = Arc::clone(&followed);
                async move {
                    followed.fetch_add(1, Ordering::SeqCst);
                    let _ = read_request_head(&mut sock).await;
                    respond(&mut sock, "200 OK", "", "").await;
                }
            }
        })
        .await;
        let location = format!("{target}/moved");
        let endpoint = spawn_fixture(move |mut sock| {
            let location = location.clone();
            async move {
                let _ = read_request_head(&mut sock).await;
                let headers = format!("Location: {location}\r\n");
                respond(&mut sock, "302 Found", &headers, "").await;
            }
        })
        .await;
        let store = Store::new(endpoint, "noite", "us-east-1");
        let keys = test_keys();
        let error = list(&store, &keys, "cells/").await.unwrap_err();
        assert!(
            matches!(
                error,
                TransferError::Store {
                    op: "list",
                    status: 302
                }
            ),
            "{error:?}"
        );
        let expected = Fetched {
            size: 0,
            sha256: sha256_hex(b""),
            headers: Vec::new(),
        };
        let error = verify(&store, &keys, "cells/x", &expected)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                TransferError::Store {
                    op: "verify",
                    status: 302
                }
            ),
            "{error:?}"
        );
        assert_eq!(
            followed.load(Ordering::SeqCst),
            0,
            "a redirect target was contacted"
        );
        let rendered = format!("{error:?} {error}");
        assert!(!rendered.contains(&store.endpoint), "{rendered}");
        assert!(!rendered.contains("Signature"), "{rendered}");
    }

    #[tokio::test]
    async fn chunked_listing_over_the_cap_fails_before_the_page_ends() {
        let endpoint = spawn_fixture(|mut sock| async move {
            let _ = read_request_head(&mut sock).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await;
            let payload = "x".repeat(96);
            let chunk = format!("{:x}\r\n{payload}\r\n", payload.len());
            let _ = sock.write_all(chunk.as_bytes()).await;
            let _ = sock.flush().await;
            // The page never ends: a reader that waits for the terminating
            // chunk hangs instead of rejecting the oversized page.
            std::future::pending::<()>().await;
        })
        .await;
        let resp = transfer_client()
            .get(format!("{endpoint}/noite?list-type=2"))
            .send()
            .await
            .unwrap();
        let error =
            tokio::time::timeout(Duration::from_secs(5), read_list_page("cells/", resp, 64))
                .await
                .expect("an oversized page must fail while streaming, not wait for the body to end")
                .unwrap_err();
        assert!(matches!(error, TransferError::Listing { .. }), "{error:?}");
        assert!(error.to_string().contains("larger"), "{error}");
    }

    #[tokio::test]
    async fn listing_page_at_the_cap_is_accepted_and_one_byte_over_is_refused() {
        let body = listing_xml(&["cells/a", "cells/b"], None);
        let served = body.clone();
        let endpoint = spawn_fixture(move |mut sock| {
            let served = served.clone();
            async move {
                let _ = read_request_head(&mut sock).await;
                respond(
                    &mut sock,
                    "200 OK",
                    "Content-Type: application/xml\r\n",
                    &served,
                )
                .await;
            }
        })
        .await;
        let url = format!("{endpoint}/noite?list-type=2");
        let resp = transfer_client().get(&url).send().await.unwrap();
        let page = read_list_page("cells/", resp, body.len()).await.unwrap();
        assert_eq!(page, body);
        let resp = transfer_client().get(&url).send().await.unwrap();
        let error = read_list_page("cells/", resp, body.len() - 1)
            .await
            .unwrap_err();
        assert!(matches!(error, TransferError::Listing { .. }), "{error:?}");
    }

    #[tokio::test]
    async fn irregular_chunks_grow_within_the_cap() {
        // Irregular chunk sizes that force several growth steps. Geometric
        // `extend_from_slice` growth would reserve 64 KiB at the fourth
        // chunk, past the 42,000-byte cap; the explicit clamp stops at it.
        let sizes = [10_000_usize, 8_000, 9_000, 7_000, 6_096];
        let body: Vec<u8> = (0..40_096).map(|index| b'a' + (index % 26) as u8).collect();
        let served = body.clone();
        let endpoint = spawn_fixture(move |mut sock| {
            let served = served.clone();
            async move {
                let _ = read_request_head(&mut sock).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let mut offset = 0;
                for size in sizes {
                    let header = format!("{size:x}\r\n");
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&served[offset..offset + size]).await;
                    let _ = sock.write_all(b"\r\n").await;
                    offset += size;
                }
                let _ = sock.write_all(b"0\r\n\r\n").await;
                let _ = sock.shutdown().await;
            }
        })
        .await;
        let resp = transfer_client()
            .get(format!("{endpoint}/noite?list-type=2"))
            .send()
            .await
            .unwrap();
        let page = read_list_page("cells/", resp, 42_000).await.unwrap();
        assert_eq!(page.as_bytes(), body.as_slice());
        assert!(
            page.capacity() <= 42_000,
            "reserved {} bytes past the 42,000-byte cap",
            page.capacity()
        );
    }

    #[tokio::test]
    async fn refused_response_returns_before_its_body_arrives() {
        let endpoint = spawn_fixture(|mut sock| async move {
            let _ = read_request_head(&mut sock).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 100000000\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = sock.flush().await;
            // Headers only; the body never arrives. Reading it would hang.
            std::future::pending::<()>().await;
        })
        .await;
        let store = Store::new(endpoint, "noite", "us-east-1");
        let keys = test_keys();
        let error = tokio::time::timeout(Duration::from_secs(5), list(&store, &keys, "cells/"))
            .await
            .expect("a non-success response must not be drained")
            .unwrap_err();
        assert!(
            matches!(
                error,
                TransferError::Store {
                    op: "list",
                    status: 503
                }
            ),
            "{error:?}"
        );
        let rendered = format!("{error:?} {error}");
        assert!(!rendered.contains(&store.endpoint), "{rendered}");
        assert!(!rendered.contains("Signature"), "{rendered}");
    }

    #[tokio::test]
    async fn list_follows_continuation_tokens_across_pages() {
        let requests = Arc::new(AtomicUsize::new(0));
        let endpoint = spawn_fixture({
            let requests = Arc::clone(&requests);
            move |mut sock| {
                let requests = Arc::clone(&requests);
                async move {
                    let head = read_request_head(&mut sock).await;
                    let page = requests.fetch_add(1, Ordering::SeqCst);
                    let body = if page == 0 {
                        listing_xml(&["cells/a"], Some("next"))
                    } else {
                        assert!(
                            head.contains("continuation-token=next"),
                            "page 2 request: {head}"
                        );
                        listing_xml(&["cells/b"], None)
                    };
                    respond(
                        &mut sock,
                        "200 OK",
                        "Content-Type: application/xml\r\n",
                        &body,
                    )
                    .await;
                }
            }
        })
        .await;
        let store = Store::new(endpoint, "noite", "us-east-1");
        let keys = test_keys();
        let listed = list(&store, &keys, "cells/").await.unwrap();
        let listed: Vec<String> = listed.into_iter().map(|object| object.key).collect();
        assert_eq!(listed, ["cells/a", "cells/b"]);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }
}
