//! R2 bucket browsing: prefix/delimiter listing, download, upload, delete.
//!
//! Cello serves an `r2_buckets` binding out of the fleet bucket under the
//! reserved `r2/<bucket_name>/` prefix: the body is a plain object, the five
//! content headers are real headers, and the rest of the record travels in
//! the `cello-r2` user-metadata entry (`docs/services/r2`). Every read and
//! write here goes through the fleet's `/_cello/admin/v1` HTTP API, which
//! owns both the stored key form and the record — the runner never encodes
//! a key or touches the store directly, so a folder listing is one
//! `POST /r2/list` call with the keys already decoded and the content
//! types in-band.
use std::path::Path;

use anyhow::Context;
use serde::Deserialize;
use serde::Serialize;

use super::admin::{self, Admin};
use super::TargetStore;
use crate::config::Config;
use crate::db::intent;
use crate::models::App;
use sqlx::SqlitePool;

/// R2's own key bound (1..=1024 bytes).
const R2_MAX_KEY_BYTES: usize = 1024;
/// Folders + files one listing page may return.
pub const R2_PAGE_LIMIT: usize = 100;
/// One delete call carries at most this many keys (the UI's bulk cap).
pub const R2_DELETE_LIMIT: usize = 100;
/// Largest object the raw download serves by default (the data download
/// serves up to the larger of this and the configured upload cap, so an
/// uploaded object is always downloadable).
pub const R2_RAW_CAP: i64 = 67_108_864;
/// Largest body the text preview reads.
const R2_PREVIEW_CAP: usize = 262_144;
/// Largest object the text preview fetches at all: anything bigger reports
/// its size with no body rather than loading megabytes to cut a 256 KiB
/// prefix. (A racing rewrite between the size check and the fetch can still
/// overshoot; the fetch cap below closes that hole, the check the
/// stored-object one.)
const R2_PREVIEW_FETCH_CAP: u64 = 1_048_576;

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2Folder {
    pub name: String,
    /// Key prefix of the folder, including its trailing `/`.
    pub prefix: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2Object {
    pub key: String,
    pub name: String,
    pub size: i64,
    pub last_modified: String,
    pub content_type: Option<String>,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2Preview {
    pub app_id: String,
    pub app_slug: String,
    pub bucket: String,
    /// The folder the page lists (decoded key prefix, `""` at the root).
    pub prefix: String,
    pub folders: Vec<R2Folder>,
    pub objects: Vec<R2Object>,
    /// Continuation token for the next page, `null` on the last one.
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2File {
    pub key: String,
    pub size: i64,
    pub truncated: bool,
    pub content_type: Option<String>,
    /// UTF-8 body (up to the preview cap); None for binary objects.
    pub text: Option<String>,
}

/// Raw object bytes plus the record header the download re-serves.
#[derive(Debug)]
pub struct R2Raw {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
}

/// A key the browser may write or delete: 1..=1024 bytes, no absolute path
/// and no `..` segment, no control character, and never a leading `-`. A
/// trailing `/` is legal — it is the folder marker.
///
/// The leading dash is refused because Cello's parser has no `--`
/// end-of-options terminator (pinned fork, `crates/cello/r2_cli.rs`): a
/// dash-led positional either refuses as `unknown option` or — when it
/// exactly matches a flag — is consumed as that flag, taking the next key
/// as its value. A `--bucket`/`--endpoint` key would redirect the call
/// onto another fleet bucket or S3 endpoint with the runner's full store
/// credentials, so the effect is not confined to the caller's bucket.
/// R2 itself allows leading dashes, so such keys fail closed with
/// `invalid key` here until Cello learns `--`.
pub fn r2_key_ok(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('-')
        && key.len() <= R2_MAX_KEY_BYTES
        && !key.starts_with('/')
        && !key.split('/').any(|segment| segment == "..")
        && !key.chars().any(char::is_control)
}

/// A folder prefix a listing may name: `""` (the bucket root) or a key that
/// passes `r2_key_ok` after its trailing `/` is normalized on.
pub fn r2_prefix_ok(prefix: &str) -> bool {
    prefix.is_empty() || r2_key_ok(prefix)
}

/// An R2 bucket (binding) name bound for Cello's first positional, mirroring
/// Cello's own `valid_resource_name` (`crates/cello/deploy.rs`): at most 64
/// characters, first `_` or ASCII alphanumeric, the rest those plus `-`.
/// The runner refuses a bad name with `invalid bucket` instead of spawning
/// Cello to refuse it — in particular a leading `-` must never reach the
/// argv, where Cello would read it as an option rather than the bucket.
pub fn r2_bucket_ok(bucket: &str) -> bool {
    !bucket.is_empty()
        && bucket.len() <= 64
        && bucket
            .chars()
            .next()
            .is_some_and(|first| first == '_' || first.is_ascii_alphanumeric())
        && bucket
            .chars()
            .skip(1)
            .all(|other| other == '_' || other == '-' || other.is_ascii_alphanumeric())
}

/// A content type (or any header value) that is safe to place in a command
/// argument and a response header.
pub fn r2_header_ok(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value.bytes().all(|byte| (0x20..0x7F).contains(&byte))
}

fn normalize_prefix(prefix: &str) -> String {
    if prefix.is_empty() || prefix.ends_with('/') {
        prefix.to_string()
    } else {
        format!("{prefix}/")
    }
}

/// One answered `POST /r2/*` call: the operation document, or the backend
/// error. A 404 is always the absent key (`object not found`, as the CLI
/// mapped the not-found object), so the service maps it without leaking
/// the store's wording; anything else stays an anyhow chain the boundary
/// scrubs.
async fn r2_post(
    admin: &Admin,
    action: &str,
    body: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let (status, bytes) = admin
        .post_json(&format!("/r2/{action}"), &body, admin::R2_TIMEOUT)
        .await?;
    if status == reqwest::StatusCode::OK {
        return serde_json::from_slice(&bytes)
            .with_context(|| format!("parse the r2 {action} reply as JSON"));
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        anyhow::bail!("object not found");
    }
    Err(super::d1::refused("r2", action, status, &bytes))
}

/// The `httpMetadata` half of a listed object. Only the content type reaches
/// the browser; the other headers stay unread rather than unparsed.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CelloHttp {
    content_type: Option<String>,
}

/// One object of a `cello r2 list --page` answer: the binding's `list()` row
/// minus `version`, `checksums` and `storageClass`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CelloPageObject {
    key: String,
    size: u64,
    etag: Option<String>,
    /// Milliseconds since the epoch, as R2 spells it.
    uploaded: i64,
    #[serde(default)]
    http_metadata: CelloHttp,
}

/// One `cello r2 list --page` answer: the files in the folder, the prefixes
/// the delimiter rolled up, and the in-band cursor that continues a
/// truncated page (absent when the listing is complete).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CelloPage {
    objects: Vec<CelloPageObject>,
    delimited_prefixes: Vec<String>,
    truncated: bool,
    cursor: Option<String>,
}

/// The rows a browser shows from one `--page` answer: `delimitedPrefixes`
/// are the folders below the listed prefix, `objects` the files in it. The
/// zero-byte marker that makes an empty folder visible answers as an object
/// whose key is the folder itself and is dropped — the folder comes back as
/// a prefix. Pure so the shape rules stay unit-testable without a store.
fn shape_page(app: &App, bucket: &str, prefix: &str, page: CelloPage) -> anyhow::Result<R2Preview> {
    let mut folders: Vec<R2Folder> = page
        .delimited_prefixes
        .into_iter()
        .map(|entry| {
            // A prefix always ends in `/`; the name is the segment before
            // it, and an empty one (a key with an empty segment) still
            // browses.
            let trimmed = entry.strip_suffix('/').unwrap_or(&entry);
            let name = trimmed.rsplit('/').next().unwrap_or("");
            R2Folder {
                name: if name.is_empty() {
                    "(empty)".to_string()
                } else {
                    name.to_string()
                },
                prefix: entry,
            }
        })
        .collect();
    folders.sort_by(|a, b| a.name.cmp(&b.name));

    let mut objects = Vec::new();
    for object in page.objects {
        if object.key.ends_with('/') {
            continue;
        }
        let name = object.key.rsplit('/').next().unwrap_or("").to_string();
        let uploaded = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(object.uploaded)
            .context("cello r2 list answered an out-of-range upload time")?;
        objects.push(R2Object {
            key: object.key,
            name,
            size: i64::try_from(object.size).unwrap_or(i64::MAX),
            last_modified: uploaded.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            content_type: object.http_metadata.content_type,
            etag: object.etag,
        });
    }
    objects.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(R2Preview {
        app_id: app.id.clone(),
        app_slug: app.slug.clone(),
        bucket: bucket.to_string(),
        prefix: prefix.to_string(),
        folders,
        objects,
        next_cursor: if page.truncated { page.cursor } else { None },
    })
}

/// One page of a bucket folder: the keys below `/` roll up into
/// `delimitedPrefixes`, the files in the folder answer with their content
/// types, and the answered `cursor` continues a truncated page past exactly
/// what it consumed.
pub async fn r2_list(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    bucket: &str,
    prefix: &str,
    cursor: Option<&str>,
    limit: usize,
) -> anyhow::Result<R2Preview> {
    if !r2_bucket_ok(bucket) {
        anyhow::bail!("invalid bucket");
    }
    if !r2_prefix_ok(prefix) {
        anyhow::bail!("invalid prefix");
    }
    let admin = Admin::resolve(cfg, pool, store).await?;
    let prefix = normalize_prefix(prefix);
    let mut body = serde_json::json!({
        "bucket": bucket,
        "prefix": prefix,
        "delimiter": "/",
        "limit": limit.clamp(1, R2_PAGE_LIMIT),
    });
    if let Some(token) = cursor {
        body["cursor"] = serde_json::Value::String(token.to_string());
    }
    let value = r2_post(&admin, "list", body).await?;
    let page: CelloPage = serde_json::from_value(value).context("parse the r2 list page")?;
    shape_page(store.app, bucket, &prefix, page)
}

/// One object record as `cello r2 head --json` reports it: the size (a
/// single-key lookup has no listing) and the real `content-type` header the
/// record carries.
struct R2Head {
    size: u64,
    content_type: Option<String>,
}

/// One head answer in the binding's shape: the size plus the record's real
/// `httpMetadata` (the CLI used to print the store's `http` spelling, which
/// this also accepts, so the content type survives either way).
#[derive(Debug, Deserialize)]
struct CelloHead {
    size: u64,
    #[serde(default, rename = "httpMetadata")]
    http_metadata: Option<CelloHttp>,
    #[serde(default, rename = "http")]
    http: Option<CelloHttp>,
}

/// The record for one key, or the not-found bail the service maps to 404.
/// A missing key answers 404 with the not-found object; the runner keeps
/// the old `object not found` bail.
async fn r2_head(admin: &Admin, bucket: &str, key: &str) -> anyhow::Result<R2Head> {
    let (status, bytes) = admin
        .get_json(
            "/r2/head",
            &[("bucket", bucket), ("key", key)],
            admin::R2_TIMEOUT,
        )
        .await?;
    if status == reqwest::StatusCode::OK {
        let head: CelloHead =
            serde_json::from_slice(&bytes).context("parse the r2 head reply as JSON")?;
        let content_type = head
            .http_metadata
            .or(head.http)
            .and_then(|http| http.content_type);
        return Ok(R2Head {
            size: head.size,
            content_type,
        });
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        anyhow::bail!("object not found");
    }
    Err(super::d1::refused("r2", "head", status, &bytes))
}

/// One object's bytes (refusing past `cap`), or the not-found bail when a
/// racing delete removed the key between the head and the read. The cap is
/// enforced while collecting, so an object that grows past its head cannot
/// swell the runner.
async fn r2_get_bytes(admin: &Admin, bucket: &str, key: &str, cap: u64) -> anyhow::Result<Vec<u8>> {
    use futures::StreamExt as _;
    let response = admin
        .get_stream(
            "/r2/get",
            &[("bucket", bucket), ("key", key)],
            admin::R2_TRANSFER_TIMEOUT,
        )
        .await?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        anyhow::bail!("object not found");
    }
    if status != reqwest::StatusCode::OK {
        let bytes = response
            .bytes()
            .await
            .with_context(|| "read the fleet r2 refusal")?;
        return Err(super::d1::refused("r2", "get", status, &bytes));
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| "read the fleet r2 stream")?;
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > cap {
            anyhow::bail!("object too large to download");
        }
    }
    Ok(bytes)
}

/// One download as a byte stream: the media type plus chunks that never
/// hold the whole object. A missing key bails `object not found` before
/// any byte is yielded (the status is answered eagerly, before the body
/// streams); larger bodies stream with `cap` enforced across chunks.
/// Small objects arrive as one chunk.
pub struct R2Stream {
    pub content_type: Option<String>,
    pub size: u64,
    pub stream: futures::stream::BoxStream<'static, Result<bytes::Bytes, std::io::Error>>,
    /// No backend child exists behind an HTTP stream, so this is always
    /// `None`: the watchdog only frees the transfer slot. Kept so the
    /// download route's watchdog call stays unchanged.
    pub pid: Option<u32>,
}

/// Stream one object's bytes (refusing past `cap`): the head decides the
/// size, one `GET /r2/get` stream supplies the bytes. Chunks must keep
/// arriving: past [`STREAM_IDLE_TIMEOUT`] without progress the stream
/// errors, so a stalled backend cannot hold the transfer slot forever.
pub async fn r2_get_stream(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    bucket: &str,
    key: &str,
    cap: i64,
) -> anyhow::Result<R2Stream> {
    r2_get_stream_with_idle(cfg, pool, store, bucket, key, cap, STREAM_IDLE_TIMEOUT).await
}

/// Inactivity budget for one download chunk: long enough for a slow disk,
/// short of any client wait budget.
pub const STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// [`r2_get_stream`] with an explicit chunk deadline (tests stall the
/// backend on purpose).
pub async fn r2_get_stream_with_idle(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    bucket: &str,
    key: &str,
    cap: i64,
    idle: std::time::Duration,
) -> anyhow::Result<R2Stream> {
    use futures::StreamExt as _;
    if !r2_bucket_ok(bucket) {
        anyhow::bail!("invalid bucket");
    }
    if !r2_key_ok(key) {
        anyhow::bail!("invalid key");
    }
    let admin = Admin::resolve(cfg, pool, store).await?;
    // The verdict arrives eagerly: a missing key bails before any byte is
    // yielded, so no verdict window is needed.
    let head = r2_head(&admin, bucket, key).await?;
    if head.size > cap.max(0) as u64 {
        anyhow::bail!("object too large to download");
    }
    let response = admin
        .get_stream(
            "/r2/get",
            &[("bucket", bucket), ("key", key)],
            admin::R2_TRANSFER_TIMEOUT,
        )
        .await?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        anyhow::bail!("object not found");
    }
    if status != reqwest::StatusCode::OK {
        let bytes = response
            .bytes()
            .await
            .with_context(|| "read the fleet r2 refusal")?;
        return Err(super::d1::refused("r2", "get", status, &bytes));
    }
    let remaining = cap.max(0) as u64;
    // Idle deadline per chunk: a stalled backend errors the stream (and,
    // upstream, frees the transfer slot) instead of holding it open. Past
    // the cap mid-body (the object grew past the head) the body ends, so
    // the content length never matches.
    let rest = futures::stream::unfold(
        (response.bytes_stream(), remaining),
        move |(mut stream, mut rem)| async move {
            if rem == 0 {
                return None;
            }
            match tokio::time::timeout(idle, stream.next()).await {
                Ok(Some(Ok(bytes))) => {
                    rem = rem.saturating_sub(bytes.len() as u64);
                    Some((Ok(bytes), (stream, rem)))
                }
                Ok(Some(Err(error))) => Some((Err(std::io::Error::other(error)), (stream, 0))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "download stalled",
                    )),
                    (stream, 0),
                )),
            }
        },
    );
    Ok(R2Stream {
        content_type: head.content_type,
        size: head.size,
        stream: Box::pin(rest),
        pid: None,
    })
}

/// Download one object's bytes (refusing past `cap`) and the media type to
/// re-serve it.
pub async fn r2_raw(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    bucket: &str,
    key: &str,
    cap: i64,
) -> anyhow::Result<R2Raw> {
    if !r2_bucket_ok(bucket) {
        anyhow::bail!("invalid bucket");
    }
    if !r2_key_ok(key) {
        anyhow::bail!("invalid key");
    }
    let admin = Admin::resolve(cfg, pool, store).await?;
    let head = r2_head(&admin, bucket, key).await?;
    if head.size > cap.max(0) as u64 {
        anyhow::bail!("object too large to download");
    }
    let bytes = r2_get_bytes(&admin, bucket, key, cap.max(0) as u64).await?;
    Ok(R2Raw {
        bytes,
        content_type: head.content_type,
    })
}

/// Whether the text preview fetches this object's body: only when the
/// recorded size fits the fetch cap. Pure so the bound stays unit-testable
/// without a store.
fn preview_fetch(size: u64) -> bool {
    size <= R2_PREVIEW_FETCH_CAP
}

/// Bounded text preview of one object (None when the body is not UTF-8, or
/// when the object is bigger than the fetch cap — its size is still
/// reported with `truncated` set).
pub async fn r2_get(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    bucket: &str,
    key: &str,
) -> anyhow::Result<R2File> {
    if !r2_bucket_ok(bucket) {
        anyhow::bail!("invalid bucket");
    }
    if !r2_key_ok(key) {
        anyhow::bail!("invalid key");
    }
    let admin = Admin::resolve(cfg, pool, store).await?;
    let head = r2_head(&admin, bucket, key).await?;
    let size = i64::try_from(head.size).unwrap_or(i64::MAX);
    if !preview_fetch(head.size) {
        return Ok(R2File {
            key: key.to_string(),
            size,
            truncated: true,
            content_type: head.content_type,
            text: None,
        });
    }
    let bytes = r2_get_bytes(&admin, bucket, key, R2_PREVIEW_FETCH_CAP).await?;
    let truncated = bytes.len() > R2_PREVIEW_CAP;
    let preview = &bytes[..bytes.len().min(R2_PREVIEW_CAP)];
    Ok(R2File {
        key: key.to_string(),
        size,
        truncated,
        content_type: head.content_type,
        text: String::from_utf8(preview.to_vec()).ok(),
    })
}

/// Write one object with the full Cello record (the five content headers and
/// the `cello-r2` metadata), exactly as a Worker's `env.BUCKET.put()` would.
/// A folder marker is the same call with an empty body and a `/` key. The
/// spool streams from disk (never buffered whole) with its length declared,
/// so an oversize body fails fast on the node's 413 instead of trickling.
pub async fn r2_put(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    bucket: &str,
    key: &str,
    content_type: Option<&str>,
    source: &Path,
) -> anyhow::Result<()> {
    if !r2_bucket_ok(bucket) {
        anyhow::bail!("invalid bucket");
    }
    if !r2_key_ok(key) {
        anyhow::bail!("invalid key");
    }
    if let Some(value) = content_type {
        if !r2_header_ok(value) {
            anyhow::bail!("invalid content type");
        }
    }
    // Everything local (key, bucket, content type, admin surface, spool) is
    // resolved before the durable arm, so a resolution failure is a provable
    // no-send that never reaches the arm. The arm re-reads the project and
    // the fence under one immediate transaction, so a hold committed while
    // this request spooled refuses here without dispatching the upload.
    let admin = Admin::resolve(cfg, pool, store).await?;
    let file = tokio::fs::File::open(source)
        .await
        .with_context(|| "open the upload spool")?;
    let len = file
        .metadata()
        .await
        .with_context(|| "stat the upload spool")?
        .len();
    let armed = intent::arm(pool, &store.app.id, intent::Operation::Put).await?;
    let mut headers = vec![("content-length".to_string(), len.to_string())];
    if let Some(value) = content_type {
        headers.push((
            "x-cello-r2-http".to_string(),
            serde_json::json!({ "contentType": value }).to_string(),
        ));
    }
    let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file));
    match admin
        .put_stream(
            "/r2/put",
            &[("bucket", bucket.to_string()), ("key", key.to_string())],
            headers,
            body,
            admin::R2_TRANSFER_TIMEOUT,
        )
        .await
    {
        Ok((status, _)) if status == reqwest::StatusCode::OK => {
            clear_acked_intent(pool, &armed).await;
            Ok(())
        }
        // Anything after dispatch is ambiguous (the bytes may have landed),
        // so the intent stays armed — like every non-spawn failure before.
        Ok((status, bytes)) => Err(super::d1::refused("r2", "put", status, &bytes)),
        Err(error) => {
            tracing::warn!(
                app_id = armed.app_id(),
                "R2 put result is unsettled; its durable intent stays armed"
            );
            Err(error)
        }
    }
}

/// Delete 1..=100 objects in one `POST /r2/delete` call.
pub async fn r2_delete_many(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    bucket: &str,
    keys: &[String],
) -> anyhow::Result<usize> {
    if keys.is_empty() || keys.len() > R2_DELETE_LIMIT {
        anyhow::bail!("select 1 to {R2_DELETE_LIMIT} objects");
    }
    if !r2_bucket_ok(bucket) {
        anyhow::bail!("invalid bucket");
    }
    for key in keys {
        if !r2_key_ok(key) {
            anyhow::bail!("invalid key");
        }
    }
    // Same durable arm as the put: local validation and the admin surface
    // first, then one immediate transaction re-reading the project and
    // fence, then the dispatch. A retained row from an earlier call never
    // blocks a new one.
    let admin = Admin::resolve(cfg, pool, store).await?;
    let armed = intent::arm(pool, &store.app.id, intent::Operation::Delete).await?;
    match r2_post(
        &admin,
        "delete",
        serde_json::json!({ "bucket": bucket, "keys": keys }),
    )
    .await
    {
        Ok(_) => {
            clear_acked_intent(pool, &armed).await;
            Ok(keys.len())
        }
        Err(error) => {
            tracing::warn!(
                app_id = armed.app_id(),
                "R2 delete result is unsettled; its durable intent stays armed"
            );
            Err(error)
        }
    }
}

/// Clear an intent only after the backend definitively acknowledged the
/// write. A failed delete leaves the row armed: the write may already have
/// landed, and a later quiesce must keep reporting it rather than silently
/// certify. The error is logged without the object key or body.
async fn clear_acked_intent(pool: &SqlitePool, armed: &intent::Intent) {
    if let Err(error) = intent::clear(pool, armed).await {
        tracing::warn!(
            app_id = armed.app_id(),
            error = %error,
            "R2 mutation acknowledged but its durable intent could not be cleared; it stays armed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AppStatus, DesiredState};

    fn test_store(app: &App) -> TargetStore<'_> {
        TargetStore { app, env: None }
    }

    /// Memory pool carrying the `test_app` row, so the scoped env builder
    /// resolves the app prefix (root keys, never the store).
    async fn test_pool() -> sqlx::SqlitePool {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app-r2', 'r2app', 'r2app', 'r2app.localhost', 'git/r2app', 's3://noite/fleets/r2app', 't', 't')",
        )
        .execute(&pool)
        .await
        .expect("app row");
        pool
    }

    fn test_app() -> App {
        App {
            id: "app-r2".into(),
            slug: "r2app".into(),
            name: "r2app".into(),
            user_id: "local".into(),
            status: AppStatus::Running,
            subdomain: "r2app.localhost".into(),
            git_prefix: "git/r2app".into(),
            fleet_bucket: "s3://noite/fleets/r2app".into(),
            listen_port: None,
            internal_port: None,
            last_deploy_sha: None,
            last_error: None,
            desired_state: DesiredState::Running,
            created_at: "t".into(),
            updated_at: "t".into(),
            asleep_since: None,
            woke_at: None,
            deployed_config: None,
            import_source: None,
            last_sync_sha: None,
            imported: false,
            fleet_hold: None,
            auto_deploy: crate::models::AutoDeploy::Eligible,
        }
    }

    /// The text preview never fetches past its cap: big objects report
    /// their size with no body instead of loading megabytes to cut a
    /// 256 KiB prefix.
    #[test]
    fn preview_fetch_skips_oversized_objects() {
        assert!(preview_fetch(0));
        assert!(preview_fetch(R2_PREVIEW_FETCH_CAP));
        assert!(!preview_fetch(R2_PREVIEW_FETCH_CAP + 1));
        assert!(!preview_fetch(u64::MAX));
    }

    /// One pointed test app: the memory pool carries the `test_app` row and
    /// the fake's port and token, so the admin client dials the fake node.
    async fn test_setup() -> (
        Config,
        sqlx::SqlitePool,
        crate::data::storage::fake_admin::FakeAdmin,
        App,
    ) {
        let pool = test_pool().await;
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        let mut app = test_app();
        app.internal_port = Some(fake.addr.port() as i64);
        fake.point_app(&pool, &app).await;
        (crate::config::config_for_tests(), pool, fake, app)
    }

    /// The root page a real fork binary answered (shape captured from
    /// 0.6.3-ryuzcorp.6): folders roll up sorted by name, files carry
    /// their content types, the folder marker answers as an object and is
    /// dropped, and a complete page carries no cursor.
    #[test]
    fn page_shapes_folders_files_and_content_types() {
        let page: CelloPage = serde_json::from_str(
            r#"{"delimitedPrefixes":["photos/","dir/","a/"],"objects":[
{"key":"top.txt","size":6,"etag":"\"abc\"","uploaded":1767225600000,"httpMetadata":{"contentType":"text/plain"},"customMetadata":{}},
{"key":"photos/","size":0,"etag":"\"d41\"","uploaded":1767225600000,"httpMetadata":{},"customMetadata":{}},
{"key":"bin.dat","size":9,"etag":null,"uploaded":1767225601000,"httpMetadata":{},"customMetadata":{}}
],"truncated":false}"#,
        )
        .unwrap();
        let preview = shape_page(&test_app(), "uploads", "", page).unwrap();
        let names: Vec<String> = preview
            .folders
            .iter()
            .map(|folder| folder.name.clone())
            .collect();
        assert_eq!(names, ["a", "dir", "photos"]);
        assert_eq!(preview.folders[0].prefix, "a/");
        let keys: Vec<String> = preview
            .objects
            .iter()
            .map(|object| object.key.clone())
            .collect();
        assert_eq!(keys, ["bin.dat", "top.txt"]);
        assert_eq!(preview.objects[1].name, "top.txt");
        assert_eq!(preview.objects[1].size, 6);
        assert_eq!(
            preview.objects[1].content_type.as_deref(),
            Some("text/plain")
        );
        assert_eq!(preview.objects[1].etag.as_deref(), Some("\"abc\""));
        assert_eq!(preview.objects[1].last_modified, "2026-01-01T00:00:00.000Z");
        assert_eq!(preview.objects[0].content_type, None);
        assert_eq!(preview.objects[0].etag, None);
        assert_eq!(preview.objects[0].last_modified, "2026-01-01T00:00:01.000Z");
        assert_eq!(preview.next_cursor, None);
    }

    /// The truncated shape (`--limit 2` against the real binary): the
    /// cursor is in-band only while the page is truncated.
    #[test]
    fn truncated_page_carries_its_cursor() {
        let page: CelloPage = serde_json::from_str(
            r#"{"delimitedPrefixes":["a/","dir/"],"objects":[],"truncated":true,"cursor":"dir/hello.txt"}"#,
        )
        .unwrap();
        let preview = shape_page(&test_app(), "uploads", "", page).unwrap();
        assert_eq!(preview.next_cursor.as_deref(), Some("dir/hello.txt"));
    }

    /// The `a/` listing answers the empty segment as the `a//` prefix,
    /// which keeps its old label.
    #[test]
    fn empty_segment_prefix_browses_as_empty() {
        let page: CelloPage =
            serde_json::from_str(r#"{"delimitedPrefixes":["a//"],"objects":[],"truncated":false}"#)
                .unwrap();
        let preview = shape_page(&test_app(), "uploads", "a/", page).unwrap();
        assert_eq!(preview.folders.len(), 1);
        assert_eq!(preview.folders[0].name, "(empty)");
        assert_eq!(preview.folders[0].prefix, "a//");
        assert!(preview.objects.is_empty());
        assert_eq!(preview.prefix, "a/");
    }

    /// A listing posts the bucket, delimiter, page shape, limit and prefix,
    /// and the answered page shapes into folders, files and no cursor.
    #[tokio::test]
    async fn list_posts_page_params_and_shapes_folders() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.r2_insert("uploads", "top.txt", b"hello!".to_vec(), Some("text/plain"));
        fake.r2_insert("uploads", "dir/a.txt", b"a".to_vec(), None);
        let preview = r2_list(&cfg, &pool, test_store(&app), "uploads", "", None, 100)
            .await
            .unwrap();
        assert_eq!(preview.objects.len(), 1);
        assert_eq!(preview.objects[0].key, "top.txt");
        assert_eq!(
            preview.objects[0].content_type.as_deref(),
            Some("text/plain")
        );
        assert_eq!(preview.folders.len(), 1);
        assert_eq!(preview.folders[0].prefix, "dir/");
        assert_eq!(preview.next_cursor, None);
        let log = fake.log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with("POST /_cello/admin/v1/r2/list"),
            "{log:?}"
        );
    }

    /// Prefix navigation and paging ride on `prefix`/`cursor`: the second
    /// page is asked for the cursor the first one answered.
    #[tokio::test]
    async fn list_pages_with_prefix_and_cursor() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.r2_insert("uploads", "dir/a.txt", b"a".to_vec(), None);
        fake.r2_insert("uploads", "dir/b.txt", b"bb".to_vec(), None);
        let first = r2_list(&cfg, &pool, test_store(&app), "uploads", "dir/", None, 1)
            .await
            .unwrap();
        assert_eq!(first.prefix, "dir/");
        assert_eq!(first.objects[0].key, "dir/a.txt");
        assert_eq!(first.next_cursor.as_deref(), Some("dir/a.txt"));
        let second = r2_list(
            &cfg,
            &pool,
            test_store(&app),
            "uploads",
            "dir/",
            first.next_cursor.as_deref(),
            1,
        )
        .await
        .unwrap();
        assert_eq!(second.objects[0].key, "dir/b.txt");
        assert_eq!(second.next_cursor, None);
        let log = fake.log();
        assert_eq!(log.len(), 2, "{log:?}");
    }

    #[tokio::test]
    async fn invalid_prefix_bails_before_http() {
        let (cfg, pool, fake, app) = test_setup().await;
        let error = r2_list(&cfg, &pool, test_store(&app), "uploads", "../", None, 100)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("invalid prefix"));
        let error = r2_list(&cfg, &pool, test_store(&app), "--bucket", "", None, 100)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("invalid bucket"));
        assert!(fake.log().is_empty());
    }

    /// A preview is a head for the record plus a get for the bytes.
    #[tokio::test]
    async fn get_returns_preview_and_content_type() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.r2_insert(
            "uploads",
            "dir/a.txt",
            b"hello\n".to_vec(),
            Some("text/plain"),
        );
        let file = r2_get(&cfg, &pool, test_store(&app), "uploads", "dir/a.txt")
            .await
            .unwrap();
        assert_eq!(file.size, 6);
        assert_eq!(file.content_type.as_deref(), Some("text/plain"));
        assert_eq!(file.text.as_deref(), Some("hello\n"));
        assert!(!file.truncated);
        let log = fake.log();
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(
            log[0].starts_with("GET /_cello/admin/v1/r2/head"),
            "{log:?}"
        );
        assert!(log[1].starts_with("GET /_cello/admin/v1/r2/get"), "{log:?}");
    }

    #[tokio::test]
    async fn get_reports_binary_bodies_as_no_text() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.r2_insert("uploads", "bin.dat", vec![0xff, 0xfe, 0x00], None);
        let file = r2_get(&cfg, &pool, test_store(&app), "uploads", "bin.dat")
            .await
            .unwrap();
        assert_eq!(file.size, 3);
        assert_eq!(file.text, None);
        assert_eq!(file.content_type, None);
    }

    #[tokio::test]
    async fn raw_serves_bytes_and_refuses_over_the_cap() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.r2_insert(
            "uploads",
            "logo.png",
            vec![0x89, b'P', b'N', b'G'],
            Some("image/png"),
        );
        let raw = r2_raw(
            &cfg,
            &pool,
            test_store(&app),
            "uploads",
            "logo.png",
            R2_RAW_CAP,
        )
        .await
        .unwrap();
        assert_eq!(raw.bytes, vec![0x89, b'P', b'N', b'G']);
        assert_eq!(raw.content_type.as_deref(), Some("image/png"));

        fake.r2_insert("uploads", "huge.bin", vec![b'x'; 8], None);
        // Lie about the size in the test by fetching with a cap below it.
        let error = r2_raw(&cfg, &pool, test_store(&app), "uploads", "huge.bin", 7)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("object too large"));
        // The refused key never downloads: two heads and one get.
        assert_eq!(fake.log().len(), 3);
    }

    /// A missing key answers 404 with the not-found object; the runner keeps
    /// the old `object not found` the service maps to 404.
    #[tokio::test]
    async fn missing_keys_read_as_not_found() {
        let (cfg, pool, _fake, app) = test_setup().await;
        let error = r2_get(&cfg, &pool, test_store(&app), "uploads", "gone.txt")
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("object not found"),
            "{error:#}"
        );
        let error = r2_raw(
            &cfg,
            &pool,
            test_store(&app),
            "uploads",
            "gone.txt",
            R2_RAW_CAP,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("object not found"),
            "{error:#}"
        );
    }

    /// A backend that stalls mid-body errors the stream with a timeout:
    /// the head answers, then no chunk arrives before the idle deadline
    /// fires, and the stream ends after the stall.
    #[tokio::test]
    async fn stalled_stream_errors_with_a_timeout() {
        use futures::StreamExt as _;
        use std::io::ErrorKind;
        let (cfg, pool, fake, app) = test_setup().await;
        fake.r2_insert("uploads", "big.bin", vec![b'x'; 2000], None);
        fake.hang_get();
        let idle = std::time::Duration::from_millis(200);
        let mut streamed = r2_get_stream_with_idle(
            &cfg,
            &pool,
            test_store(&app),
            "uploads",
            "big.bin",
            R2_RAW_CAP,
            idle,
        )
        .await
        .expect("stream opens on the answered head");
        assert_eq!(streamed.size, 2000);
        let err = streamed
            .stream
            .next()
            .await
            .expect("item")
            .expect_err("stall errors");
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert!(
            streamed.stream.next().await.is_none(),
            "stream ends after the stall"
        );
    }

    /// A streamed download carries the head's size and media type and
    /// yields the whole body within the cap.
    #[tokio::test]
    async fn streamed_download_yields_bytes_within_the_cap() {
        use futures::StreamExt as _;
        let (cfg, pool, fake, app) = test_setup().await;
        fake.r2_insert("uploads", "a.bin", b"hello".to_vec(), Some("text/plain"));
        let mut streamed = r2_get_stream(
            &cfg,
            &pool,
            test_store(&app),
            "uploads",
            "a.bin",
            R2_RAW_CAP,
        )
        .await
        .expect("stream opens");
        assert_eq!(streamed.size, 5);
        assert_eq!(streamed.content_type.as_deref(), Some("text/plain"));
        assert!(streamed.pid.is_none(), "no backend child exists to kill");
        let mut bytes = Vec::new();
        while let Some(chunk) = streamed.stream.next().await {
            bytes.extend_from_slice(&chunk.expect("chunk"));
        }
        assert_eq!(bytes, b"hello");
    }

    /// Anything but the 404 not-found object still fails loudly: a 500
    /// with the backend's message propagates instead of reading as absent
    /// (and, on the write path, the intent stays armed).
    #[tokio::test]
    async fn non_not_found_failures_propagate() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.fail_next(500, "transport blew up");
        let dir = std::env::temp_dir().join(format!("noite-r2-fail-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("body.bin");
        std::fs::write(&source, b"payload").unwrap();
        let error = r2_put(
            &cfg,
            &pool,
            test_store(&app),
            "uploads",
            "doomed.bin",
            None,
            &source,
        )
        .await
        .unwrap_err();
        assert!(
            !format!("{error:#}").contains("object not found"),
            "{error:#}"
        );
        assert!(
            format!("{error:#}").contains("transport blew up"),
            "{error:#}"
        );
        assert_eq!(
            intent::unsettled(&pool, "app-r2").await.expect("count"),
            1,
            "an uncertain write leaves its intent armed"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_keys_reject_traversal_absolute_and_control_characters() {
        assert!(r2_key_ok("dir/file.txt"));
        assert!(r2_key_ok("folder/"));
        assert!(r2_key_ok("a//b"), "an empty segment is legal to read");
        assert!(!r2_key_ok(""));
        assert!(!r2_key_ok("/etc/passwd"));
        assert!(!r2_key_ok("../escape"));
        assert!(!r2_key_ok("a/../b"));
        assert!(!r2_key_ok("a\nb"));
        assert!(!r2_key_ok(&"x".repeat(R2_MAX_KEY_BYTES + 1)));
        assert!(r2_key_ok(&"x".repeat(R2_MAX_KEY_BYTES)));
    }

    #[test]
    fn prefixes_allow_the_bucket_root_only_as_empty() {
        assert!(r2_prefix_ok(""));
        assert!(r2_prefix_ok("dir/"));
        assert!(r2_prefix_ok("a/b/"));
        assert!(!r2_prefix_ok("/abs/"));
        assert!(!r2_prefix_ok("../"));
        assert!(!r2_prefix_ok("a/../"));
    }

    #[test]
    fn content_types_reject_header_injection() {
        assert!(r2_header_ok("image/png"));
        assert!(!r2_header_ok("image/png\r\nx: y"));
        assert!(!r2_header_ok(""));
    }

    /// Cello's parser has no `--` terminator, so a dash-led key either
    /// refuses as `unknown option` or — when it exactly matches a flag —
    /// is consumed as that flag with the next key as its value. The
    /// validator must refuse them before they reach the argv.
    #[test]
    fn write_keys_reject_leading_dash() {
        assert!(!r2_key_ok("--bucket"));
        assert!(!r2_key_ok("--endpoint=http://127.0.0.1:9"));
        assert!(!r2_key_ok("-x"));
        assert!(!r2_prefix_ok("-dir/"));
        assert!(r2_key_ok("dir/file.txt"));
    }

    /// An option-shaped key must fail closed with `invalid key` without
    /// dialing the fleet: `delete` is the variadic verb where a `--bucket`
    /// key would otherwise redirect the call onto another fleet bucket.
    #[tokio::test]
    async fn option_like_delete_keys_never_dial() {
        let (cfg, pool, fake, app) = test_setup().await;
        for keys in [
            vec![
                "--bucket".to_string(),
                "s3://noite/fleets/other".to_string(),
            ],
            vec![
                "a.txt".to_string(),
                "--endpoint".to_string(),
                "http://127.0.0.1:9".to_string(),
            ],
        ] {
            let error = r2_delete_many(&cfg, &pool, test_store(&app), "uploads", &keys)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("invalid key"), "{error:#}");
        }
        assert!(fake.log().is_empty());
    }

    /// A dash-led bucket must fail closed with `invalid bucket` without
    /// dialing — on every verb, including the reads that never validated
    /// it before the HTTP cutover.
    #[tokio::test]
    async fn option_like_buckets_never_dial() {
        let (cfg, pool, fake, app) = test_setup().await;
        let error = r2_list(&cfg, &pool, test_store(&app), "--bucket", "", None, 100)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("invalid bucket"), "{error:#}");
        let error = r2_get(&cfg, &pool, test_store(&app), "--endpoint", "a.txt")
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("invalid bucket"), "{error:#}");
        assert!(fake.log().is_empty());
    }

    /// A parked fleet has no internal listener to dial: the call fails
    /// before any HTTP without arming an intent — the same fail-closed
    /// shape the CLI's missing fleet answered with.
    #[tokio::test]
    async fn parked_fleet_bails_before_http() {
        // test_app() carries no internal port: nothing is listening there.
        let pool = test_pool().await;
        let cfg = crate::config::config_for_tests();
        let dir = std::env::temp_dir().join(format!("noite-r2-parked-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("body.bin");
        std::fs::write(&source, b"payload").unwrap();
        let error = r2_put(
            &cfg,
            &pool,
            test_store(&test_app()),
            "uploads",
            "a.bin",
            None,
            &source,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("no internal listener"),
            "{error:#}"
        );
        assert_eq!(intent::unsettled(&pool, "app-r2").await.expect("count"), 0);
        std::fs::remove_dir_all(&dir).ok();
        pool.close().await;
    }

    #[test]
    fn nested_page_prefix_is_normalized() {
        assert_eq!(normalize_prefix(""), "");
        assert_eq!(normalize_prefix("dir"), "dir/");
        assert_eq!(normalize_prefix("dir/"), "dir/");
    }

    /// The bucket validator mirrors Cello's `valid_resource_name`: real
    /// binding names pass, and anything that would parse as an option —
    /// or that Cello would refuse — fails here instead of at the spawn.
    #[test]
    fn buckets_match_cello_resource_names() {
        assert!(r2_bucket_ok("uploads"));
        assert!(r2_bucket_ok("_private"));
        assert!(r2_bucket_ok("a-b_c9"));
        assert!(!r2_bucket_ok(""));
        assert!(!r2_bucket_ok("--bucket"));
        assert!(!r2_bucket_ok("-uploads"));
        assert!(!r2_bucket_ok("a/b"));
        assert!(!r2_bucket_ok("a b"));
        assert!(!r2_bucket_ok(&"x".repeat(65)));
        assert!(r2_bucket_ok(&"x".repeat(64)));
    }

    /// Insert the app row `test_app()`/`test_pool()` assume, plus an
    /// arbitrary second project for cross-project intent tests.
    async fn seed_app(pool: &SqlitePool, id: &str, slug: &str) {
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 't', 't')",
        )
        .bind(id)
        .bind(slug)
        .bind(slug)
        .bind(format!("{slug}.localhost"))
        .bind(format!("git/{slug}"))
        .bind(format!("s3://noite/fleets/{slug}"))
        .execute(pool)
        .await
        .expect("app row");
    }

    /// A definitive positive acknowledgement clears exactly that intent:
    /// an ordinary successful put leaves no success history behind.
    #[tokio::test]
    async fn acknowledged_put_clears_its_durable_intent() {
        let (cfg, pool, fake, app) = test_setup().await;
        let dir = std::env::temp_dir().join(format!("noite-r2-put-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("body.bin");
        std::fs::write(&source, b"payload").unwrap();
        r2_put(
            &cfg,
            &pool,
            test_store(&app),
            "uploads",
            "a.bin",
            Some("text/plain"),
            &source,
        )
        .await
        .expect("put");
        assert_eq!(intent::unsettled(&pool, "app-r2").await.expect("count"), 0);
        let log = fake.log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].starts_with("PUT /_cello/admin/v1/r2/put"), "{log:?}");
        assert_eq!(
            fake.r2_get_bytes("uploads", "a.bin"),
            Some(b"payload".to_vec())
        );
        std::fs::remove_dir_all(&dir).ok();
        pool.close().await;
    }

    /// The delete path shares the arm/clear seam: a positive acknowledgement
    /// leaves no row behind.
    #[tokio::test]
    async fn acknowledged_delete_clears_its_durable_intent() {
        let (cfg, pool, fake, app) = test_setup().await;
        fake.r2_insert("uploads", "a.bin", b"payload".to_vec(), None);
        let keys = vec!["a.bin".to_string()];
        let deleted = r2_delete_many(&cfg, &pool, test_store(&app), "uploads", &keys)
            .await
            .expect("delete");
        assert_eq!(deleted, 1);
        assert_eq!(intent::unsettled(&pool, "app-r2").await.expect("count"), 0);
        let log = fake.log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with("POST /_cello/admin/v1/r2/delete"),
            "{log:?}"
        );
        assert_eq!(fake.r2_get_bytes("uploads", "a.bin"), None);
        pool.close().await;
    }

    /// A write that did not definitively succeed keeps its row across a
    /// process/pool boundary: nothing about returning an error settles what
    /// the store may already have accepted.
    #[tokio::test]
    async fn uncertain_write_keeps_its_intent_across_pool_reopen() {
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        let dir = crate::testutil::TempDir::new("noite-intent-reopen");
        let url = format!(
            "sqlite:{}?mode=rwc",
            dir.path().join("noite.sqlite").display()
        );
        let pool = crate::db::connect(&url).await.expect("file pool");
        seed_app(&pool, "app-r2", "r2app").await;
        let mut app = test_app();
        app.internal_port = Some(fake.addr.port() as i64);
        fake.point_app(&pool, &app).await;
        let cfg = crate::config::config_for_tests();
        let spool = dir.path().join("body.bin");
        std::fs::write(&spool, b"payload").unwrap();
        fake.fail_next(500, "backend exploded");
        let error = r2_put(
            &cfg,
            &pool,
            test_store(&app),
            "uploads",
            "a.bin",
            None,
            &spool,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("backend exploded"),
            "{error:#}"
        );
        assert_eq!(
            intent::unsettled(&pool, "app-r2").await.expect("count"),
            1,
            "an uncertain write leaves its intent armed"
        );
        pool.close().await;

        let reopened = crate::db::connect(&url).await.expect("reopen");
        assert_eq!(
            intent::unsettled(&reopened, "app-r2")
                .await
                .expect("reopened count"),
            1,
            "the intent survives the pool/process boundary"
        );
        reopened.close().await;
    }

    /// A hold committed after admission but before the arm refuses at the
    /// seam: nothing is dispatched and no intent is armed.
    #[tokio::test]
    async fn late_arm_after_a_committed_hold_refuses_before_dispatch() {
        let (cfg, pool, fake, app) = test_setup().await;
        crate::db::fence::begin(&pool, "app-r2", "f1", "key", "principal")
            .await
            .expect("fence row");
        let dir = std::env::temp_dir().join(format!("noite-r2-hold-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("body.bin");
        std::fs::write(&source, b"payload").unwrap();
        let error = r2_put(
            &cfg,
            &pool,
            test_store(&app),
            "uploads",
            "a.bin",
            None,
            &source,
        )
        .await
        .unwrap_err();
        let refusal = error
            .downcast_ref::<intent::ArmError>()
            .expect("a typed arm refusal");
        assert!(matches!(refusal, intent::ArmError::Quiesced), "{refusal:?}");
        assert!(
            fake.log().is_empty(),
            "a fenced arm must not dial the fleet"
        );
        assert_eq!(intent::unsettled(&pool, "app-r2").await.expect("count"), 0);
        std::fs::remove_dir_all(&dir).ok();
        pool.close().await;
    }

    /// A retained row for project A never blocks a new mutation for project
    /// B, and B's own acknowledgement clears only B's row.
    #[tokio::test]
    async fn retained_intent_for_one_project_does_not_block_another() {
        let (cfg, pool, fake, app) = test_setup().await;
        seed_app(&pool, "app-other", "other").await;
        let retained = intent::arm(&pool, "app-other", intent::Operation::Delete)
            .await
            .expect("retain A");
        let dir = std::env::temp_dir().join(format!("noite-r2-cross-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("body.bin");
        std::fs::write(&source, b"payload").unwrap();
        r2_put(
            &cfg,
            &pool,
            test_store(&app),
            "uploads",
            "a.bin",
            None,
            &source,
        )
        .await
        .expect("B succeeds despite A's intent");
        assert_eq!(
            intent::unsettled(&pool, "app-r2").await.expect("B count"),
            0
        );
        assert_eq!(
            intent::unsettled(&pool, "app-other")
                .await
                .expect("A count"),
            1,
            "B's acknowledgement does not clear A's row"
        );
        assert_eq!(fake.log().len(), 1);
        drop(retained);
        std::fs::remove_dir_all(&dir).ok();
        pool.close().await;
    }
}
