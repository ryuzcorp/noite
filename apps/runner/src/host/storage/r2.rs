//! R2 bucket browsing: prefix/delimiter listing, download, upload, delete.
//!
//! Cello serves an `r2_buckets` binding out of the fleet bucket under the
//! reserved `r2/<bucket_name>/` prefix: the body is a plain object, the five
//! content headers are real headers, and the rest of the record travels in
//! the `cello-r2` user-metadata entry (`docs/services/r2`). Every read and
//! write here goes through the `cello r2` CLI, which owns both the stored
//! key form and the record — the runner never encodes a key or touches the
//! store directly, so a folder listing is one `list --page` call with the
//! keys already decoded and the content types in-band.
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use serde::Deserialize;
use serde::Serialize;

use super::TargetStore;
use crate::config::Config;
use crate::db::intent;
use crate::host::{exec, s3};
use crate::models::App;
use sqlx::SqlitePool;

/// R2's own key bound (1..=1024 bytes).
const R2_MAX_KEY_BYTES: usize = 1024;
/// Folders + files one listing page may return.
pub const R2_PAGE_LIMIT: usize = 100;
/// One delete call carries at most this many keys (the UI's bulk cap).
pub const R2_DELETE_LIMIT: usize = 100;
/// Largest object the raw download serves by default (the v2 data download
/// serves up to the larger of this and the configured upload cap, so an
/// uploaded object is always downloadable).
pub const R2_RAW_CAP: i64 = 67_108_864;
/// Largest body the text preview reads.
const R2_PREVIEW_CAP: usize = 262_144;
/// Largest object the text preview fetches at all: anything bigger reports
/// its size with no body rather than loading megabytes to cut a 256 KiB
/// prefix. (A racing rewrite between the size check and the fetch can still
/// overshoot; the check closes the stored-object hole, not a live swap.)
const R2_PREVIEW_FETCH_CAP: u64 = 1_048_576;
const CELD_TIMEOUT: Duration = Duration::from_secs(120);
const CELD_UPLOAD_TIMEOUT: Duration = Duration::from_secs(600);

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

/// Run one `cello` subcommand against the fleet's own bucket.
async fn run_cello(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    args: &[&str],
    timeout: Duration,
) -> anyhow::Result<String> {
    let env_owned = s3::cello_cli_env_scoped(pool, cfg, store).await?;
    run_cello_with_env(cfg, &env_owned, args, timeout).await
}

/// Run one `cello` subcommand with credentials already resolved: the write
/// path resolves them *before* arming its durable intent, so a credential
/// failure is a provable no-send that never reaches the arm.
async fn run_cello_with_env(
    cfg: &Config,
    env_owned: &[(&'static str, String)],
    args: &[&str],
    timeout: Duration,
) -> anyhow::Result<String> {
    let env: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    exec::run_cmd(&cfg.cello_bin, args, None, &env, timeout).await
}

/// Run one `cello` subcommand and return its output however it exited. An
/// absent key prints its verdict on stdout with exit 1, so the reads —
/// not the spawn — decide what the status means. `stdin` feeds the child's
/// input when present (`r2 get` passes an empty one to close the pipe —
/// `cello r2 get` never reads stdin, so the closed pipe is never observed);
/// `None` leaves stdin inherited.
async fn run_cello_output(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> anyhow::Result<exec::CmdOutput> {
    let env_owned = s3::cello_cli_env_scoped(pool, cfg, store).await?;
    let env: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    exec::run_cmd_output_stdin(&cfg.cello_bin, args, stdin, None, &env, timeout).await
}

/// The absent-key object `cello r2 head|get --json` prints on stdout with
/// exit 1 (`{"error":"not_found","bucket":...,"key":...}`): match the
/// error field, never the English stderr.
fn is_not_found(stdout: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return false;
    };
    value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|error| error == "not_found")
}

/// The fleet options every `cello r2` call carries.
fn fleet_args<'a>(store: TargetStore<'a>, cfg: &'a Config) -> [&'a str; 4] {
    ["--bucket", store.bucket(), "--endpoint", &cfg.s3_endpoint]
}

/// One `cello r2 <verb>` argv: the verb, the bucket Cello reads as the arg
/// right after it, then every fleet/option arg, then the user keys last.
/// The bucket must stay third — Cello takes it positionally before its
/// flag loop, so a flag placed ahead of it reads as the bucket going
/// missing. Cello accepts its flags anywhere and has no `--` terminator,
/// so keys go last by construction but every one is still validated:
/// a leading-dash positional parses as an option even in last place.
fn r2_argv<'a>(
    verb: &'static str,
    bucket: &'a str,
    keys: &[&'a str],
    options: &[&'a str],
    fleet: &[&'a str],
) -> anyhow::Result<Vec<&'a str>> {
    if !r2_bucket_ok(bucket) {
        anyhow::bail!("invalid bucket");
    }
    for key in keys {
        if !r2_key_ok(key) {
            anyhow::bail!("invalid key");
        }
    }
    let mut args = Vec::with_capacity(2 + 1 + fleet.len() + options.len() + keys.len());
    args.push("r2");
    args.push(verb);
    args.push(bucket);
    args.extend_from_slice(fleet);
    args.extend_from_slice(options);
    args.extend_from_slice(keys);
    Ok(args)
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
    if !r2_prefix_ok(prefix) {
        anyhow::bail!("invalid prefix");
    }
    let prefix = normalize_prefix(prefix);
    let fleet = fleet_args(store, cfg);
    let limit_arg = limit.clamp(1, R2_PAGE_LIMIT).to_string();
    let mut options: Vec<&str> = vec!["--delimiter", "/", "--page", "--limit", &limit_arg];
    if !prefix.is_empty() {
        options.push("--prefix");
        options.push(&prefix);
    }
    if let Some(token) = cursor {
        options.push("--cursor");
        options.push(token);
    }
    let args = r2_argv("list", bucket, &[], &options, &fleet)?;
    let out = run_cello(cfg, pool, store, &args, CELD_TIMEOUT).await?;
    let page: CelloPage = serde_json::from_str(&out).context("parse cello r2 list --page")?;
    shape_page(store.app, bucket, &prefix, page)
}

/// One object record as `cello r2 head --json` reports it: the size (a
/// single-key lookup has no listing) and the real `content-type` header the
/// record carries.
struct R2Head {
    size: u64,
    content_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CelloHead {
    size: u64,
    #[serde(default)]
    http: CelloHttp,
}

/// The record for one key, or the not-found bail the service maps to 404.
/// A missing key prints the not-found object on stdout with exit 1; the
/// runner keeps the old `object not found` bail, detected from the
/// object's error field instead of the English stderr.
async fn r2_head(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    bucket: &str,
    key: &str,
) -> anyhow::Result<R2Head> {
    let fleet = fleet_args(store, cfg);
    let args = r2_argv("head", bucket, &[key], &["--json"], &fleet)?;
    let output = run_cello_output(cfg, pool, store, &args, None, CELD_TIMEOUT).await?;
    if output.status.success() {
        let out = String::from_utf8_lossy(&output.stdout);
        let head: CelloHead = serde_json::from_str(&out).context("parse cello r2 head --json")?;
        return Ok(R2Head {
            size: head.size,
            content_type: head.http.content_type,
        });
    }
    if is_not_found(&output.stdout) {
        anyhow::bail!("object not found")
    }
    let err = String::from_utf8_lossy(&output.stderr);
    let out = String::from_utf8_lossy(&output.stdout);
    anyhow::bail!(
        "{} {:?} exit {:?}\n{err}{out}",
        cfg.cello_bin,
        args,
        output.status.code()
    )
}

/// One object's bytes, or the not-found bail when a racing delete removed
/// the key between the head and the read. `--json` leaves a found key's
/// bytes untouched; a missing key prints the not-found object instead.
async fn r2_get_bytes(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    bucket: &str,
    key: &str,
) -> anyhow::Result<Vec<u8>> {
    let fleet = fleet_args(store, cfg);
    let args = r2_argv("get", bucket, &[key], &["--json"], &fleet)?;
    let output = run_cello_output(cfg, pool, store, &args, Some(&[]), CELD_UPLOAD_TIMEOUT).await?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    if is_not_found(&output.stdout) {
        anyhow::bail!("object not found")
    }
    let err = String::from_utf8_lossy(&output.stderr);
    let out = String::from_utf8_lossy(&output.stdout);
    anyhow::bail!(
        "{} {:?} exit {:?}\n{err}{out}",
        cfg.cello_bin,
        args,
        output.status.code()
    )
}

/// One download as a byte stream: the media type plus chunks that never
/// hold the whole object. A missing key bails `object not found` before
/// any byte is yielded (the verdict is tiny, so reading up to 1 KiB past
/// EOF proves absence); larger bodies stream with `cap` enforced across
/// chunks, killing the child on a cut. Small objects arrive as one chunk.
pub struct R2Stream {
    pub content_type: Option<String>,
    pub size: u64,
    pub stream: futures::stream::BoxStream<'static, Result<bytes::Bytes, std::io::Error>>,
    /// The backend child's pid (its process group id): a watchdog can kill
    /// the group when the stream is never polled again.
    pub pid: Option<u32>,
}

/// Stream one object's bytes (refusing past `cap`): the head decides the
/// size, one `cello r2 get` child supplies the bytes. Chunks must keep
/// arriving: past [`STREAM_IDLE_TIMEOUT`] without progress the child is
/// killed and the stream errors, so a stalled backend cannot hold the
/// transfer slot forever.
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
    if !r2_key_ok(key) {
        anyhow::bail!("invalid key");
    }
    let head = r2_head(cfg, pool, store, bucket, key).await?;
    if head.size > cap.max(0) as u64 {
        anyhow::bail!("object too large to download");
    }
    let fleet = fleet_args(store, cfg);
    let args = r2_argv("get", bucket, &[key], &["--json"], &fleet)?;
    let owned: Vec<String> = args.into_iter().map(str::to_string).collect();
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    let env_owned = s3::cello_cli_env_scoped(pool, cfg, store).await?;
    let env: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let mut child = exec::RawChildStream::spawn(&cfg.cello_bin, &refs, None, &env)?;
    let mut slot_pid = child.pid();
    // Verdict window: past 1 KiB without EOF the key exists (absence
    // prints only the tiny verdict, then EOF), so large bodies stream on
    // the first chunk while small ones buffer whole. The window has the
    // same idle deadline as every later chunk.
    let mut prefix = Vec::new();
    let mut eof = false;
    while prefix.len() <= 1024 && !eof {
        match tokio::time::timeout(idle, child.next_chunk(64 * 1024)).await {
            Ok(Ok(Some(chunk))) => prefix.extend_from_slice(&chunk),
            Ok(Ok(None)) => eof = true,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                child.abort().await;
                anyhow::bail!("download stalled")
            }
        }
    }
    let slot = if eof {
        let (status, err) = match tokio::time::timeout(idle, child.finish()).await {
            Ok(finished) => finished?,
            Err(_) => anyhow::bail!("download stalled"),
        };
        // Reaped above: there is no pid left for a watchdog to kill.
        slot_pid = None;
        if is_not_found(&prefix) {
            anyhow::bail!("object not found")
        }
        if !status.success() {
            anyhow::bail!(
                "{} r2 get exit {:?}\n{}",
                cfg.cello_bin,
                status.code(),
                String::from_utf8_lossy(&err)
            )
        }
        None
    } else {
        Some(child)
    };
    let remaining = cap.max(0) as u64 - prefix.len().min(cap.max(0) as usize) as u64;
    let first = Some(bytes::Bytes::from(prefix));
    let rest = futures::stream::unfold((slot, remaining, first), move |state| async move {
        let (mut slot, mut rem, first) = state;
        if let Some(bytes) = first {
            return Some((Ok(bytes), (slot, rem, None)));
        }
        let mut child = slot.take()?;
        if rem == 0 {
            // Over the cap mid-body (the object grew past the head):
            // end the body so the content length never matches.
            child.abort().await;
            return None;
        }
        // Idle deadline per chunk: a stalled backend errors the stream
        // (killing the child and, upstream, freeing the transfer slot)
        // instead of holding it open.
        match tokio::time::timeout(idle, child.next_chunk(rem.min(64 * 1024) as usize)).await {
            Ok(Ok(Some(bytes))) => {
                rem -= bytes.len() as u64;
                Some((Ok(bytes), (Some(child), rem, None)))
            }
            Ok(Ok(None)) => {
                let finished = tokio::time::timeout(idle, child.finish()).await;
                match finished {
                    Ok(Ok((status, err))) if !status.success() => {
                        tracing::warn!(
                            code = status.code(),
                            err = %String::from_utf8_lossy(&err),
                            "cello r2 get failed after streaming started"
                        );
                    }
                    Ok(Err(err)) => tracing::warn!(%err, "cello r2 get reap failed"),
                    Ok(Ok(_)) => {}
                    Err(_) => tracing::warn!("cello r2 get reap timed out"),
                }
                None
            }
            Ok(Err(err)) => Some((Err(std::io::Error::other(err)), (None, 0, None))),
            Err(_) => {
                child.abort().await;
                Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "download stalled",
                    )),
                    (None, 0, None),
                ))
            }
        }
    });
    Ok(R2Stream {
        content_type: head.content_type,
        size: head.size,
        stream: Box::pin(rest),
        pid: slot_pid,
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
    if !r2_key_ok(key) {
        anyhow::bail!("invalid key");
    }
    let head = r2_head(cfg, pool, store, bucket, key).await?;
    if head.size > cap.max(0) as u64 {
        anyhow::bail!("object too large to download");
    }
    let bytes = r2_get_bytes(cfg, pool, store, bucket, key).await?;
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
    if !r2_key_ok(key) {
        anyhow::bail!("invalid key");
    }
    let head = r2_head(cfg, pool, store, bucket, key).await?;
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
    let bytes = r2_get_bytes(cfg, pool, store, bucket, key).await?;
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
/// A folder marker is the same call with an empty body and a `/` key.
pub async fn r2_put(
    cfg: &Config,
    pool: &SqlitePool,
    store: TargetStore<'_>,
    bucket: &str,
    key: &str,
    content_type: Option<&str>,
    source: &Path,
) -> anyhow::Result<()> {
    if let Some(value) = content_type {
        if !r2_header_ok(value) {
            anyhow::bail!("invalid content type");
        }
    }
    let path = source
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("upload path is not UTF-8"))?;
    let fleet = fleet_args(store, cfg);
    let mut options: Vec<&str> = vec!["--path", path];
    if let Some(value) = content_type {
        options.push("--content-type");
        options.push(value);
    }
    let args = r2_argv("put", bucket, &[key], &options, &fleet)?;
    // Everything local (key, bucket, content type, credentials) is validated
    // before the durable arm. The arm re-reads the project and the fence under
    // one immediate transaction, so a hold committed while this request
    // spooled refuses here without launching the child.
    let env = s3::cello_cli_env_scoped(pool, cfg, store).await?;
    let armed = intent::arm(pool, &store.app.id, intent::Operation::Put).await?;
    match run_cello_with_env(cfg, &env, &args, CELD_UPLOAD_TIMEOUT).await {
        Ok(_) => {
            clear_acked_intent(pool, &armed).await;
            Ok(())
        }
        Err(error) => {
            if provably_not_sent(&error) {
                clear_acked_intent(pool, &armed).await;
            } else {
                tracing::warn!(
                    app_id = armed.app_id(),
                    "R2 put result is unsettled; its durable intent stays armed"
                );
            }
            Err(error)
        }
    }
}

/// Delete 1..=100 objects in one `cello r2 delete` call.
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
    let fleet = fleet_args(store, cfg);
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let args = r2_argv("delete", bucket, &key_refs, &[], &fleet)?;
    // Same durable arm as the put: local validation and credentials first,
    // then one immediate transaction re-reading the project and fence, then
    // the child. A retained row from an earlier call never blocks a new one.
    let env = s3::cello_cli_env_scoped(pool, cfg, store).await?;
    let armed = intent::arm(pool, &store.app.id, intent::Operation::Delete).await?;
    match run_cello_with_env(cfg, &env, &args, CELD_TIMEOUT).await {
        Ok(_) => {
            clear_acked_intent(pool, &armed).await;
            Ok(keys.len())
        }
        Err(error) => {
            if provably_not_sent(&error) {
                clear_acked_intent(pool, &armed).await;
            } else {
                tracing::warn!(
                    app_id = armed.app_id(),
                    "R2 delete result is unsettled; its durable intent stays armed"
                );
            }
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

/// The one backend failure that proves nothing was sent: [`exec`] wraps
/// exactly `Command::spawn` with the `spawn {program}` context, and a spawn
/// error means no child existed to write. A timeout, a signal, a non-zero
/// exit, a cancellation, a lost response or a restart all stay ambiguous and
/// keep the intent armed.
fn provably_not_sent(error: &anyhow::Error) -> bool {
    error.to_string().starts_with("spawn ")
        && error
            .chain()
            .any(|cause| cause.downcast_ref::<std::io::Error>().is_some())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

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

    /// A fake `cello`: appends its argv to `invocations.log`, fails once
    /// when `fail-next` exists (file content to stderr, exit 1), and
    /// otherwise answers `list`/`head` from `<verb>.json` and `get` from
    /// `body.bin`. Fixtures live next to the script so no env injection is
    /// needed — the runner clears the environment it spawns with.
    struct FakeCello {
        dir: PathBuf,
    }

    /// The committed fake script every R2 seam test links to.
    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-cello-r2.sh")
    }

    impl FakeCello {
        fn spawn() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("noite-fake-r2-cello-{}", crate::models::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            // A symlink to the committed script, never a fresh file:
            // exec'ing freshly-written files under parallel load
            // spuriously fails with ETXTBSY, while the committed inode
            // stays stable.
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(fixture(), dir.join("cello")).unwrap();
            }
            #[cfg(not(unix))]
            {
                std::fs::copy(fixture(), dir.join("cello")).unwrap();
            }
            Self { dir }
        }

        fn cfg(&self) -> Config {
            let mut cfg = crate::config::config_for_tests();
            cfg.cello_bin = self.dir.join("cello").to_string_lossy().into_owned();
            cfg.credentials = crate::host::credentials::Credentials::Root {
                reason: "r2 seam tests never touch the store".into(),
            };
            cfg
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            std::fs::write(self.dir.join(name), bytes).unwrap();
        }

        fn fail_next(&self, message: &str) {
            self.write("fail-next", message.as_bytes());
        }

        fn fail_next_stdout(&self, bytes: &[u8]) {
            self.write("fail-next-stdout", bytes);
        }

        fn invocations(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("invocations.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    impl Drop for FakeCello {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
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

    /// A listing runs exactly the fork's spelling: delimiter, page shape,
    /// limit and prefix, with the fleet's bucket and endpoint — and the
    /// answered page shapes into folders, files and no cursor.
    #[tokio::test]
    async fn list_shells_out_to_cello_r2_list() {
        let fake = FakeCello::spawn();
        fake.write(
            "list.json",
            br#"{"delimitedPrefixes":["dir/"],"objects":[{"key":"top.txt","size":6,"etag":null,"uploaded":1767225600000,"httpMetadata":{"contentType":"text/plain"}}],"truncated":false}"#,
        );
        let preview = r2_list(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "",
            None,
            100,
        )
        .await
        .unwrap();
        assert_eq!(preview.objects.len(), 1);
        assert_eq!(
            preview.objects[0].content_type.as_deref(),
            Some("text/plain")
        );
        assert_eq!(preview.folders.len(), 1);
        assert_eq!(preview.next_cursor, None);
        let calls = fake.invocations();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(
            calls[0].starts_with(
                "r2 list uploads --bucket s3://noite/fleets/r2app --endpoint http://rustfs:9000 --delimiter / --page --limit 100"
            ),
            "{calls:?}"
        );
        assert!(!calls[0].contains("--prefix"), "{calls:?}");
        assert!(!calls[0].contains("--cursor"), "{calls:?}");
    }

    /// Prefix navigation and paging ride on `--prefix`/`--cursor`: the
    /// second page is asked for the cursor the first one answered.
    #[tokio::test]
    async fn list_pages_with_prefix_and_cursor() {
        let fake = FakeCello::spawn();
        fake.write(
            "list.json",
            br#"{"delimitedPrefixes":[],"objects":[{"key":"dir/a.txt","size":1,"etag":null,"uploaded":1767225600000,"httpMetadata":{}}],"truncated":true,"cursor":"dir/a.txt"}"#,
        );
        let first = r2_list(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "dir/",
            None,
            1,
        )
        .await
        .unwrap();
        assert_eq!(first.prefix, "dir/");
        assert_eq!(first.next_cursor.as_deref(), Some("dir/a.txt"));
        fake.write(
            "list.json",
            br#"{"delimitedPrefixes":[],"objects":[{"key":"dir/b.txt","size":2,"etag":null,"uploaded":1767225600000,"httpMetadata":{}}],"truncated":false}"#,
        );
        let second = r2_list(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "dir/",
            first.next_cursor.as_deref(),
            1,
        )
        .await
        .unwrap();
        assert_eq!(second.objects[0].key, "dir/b.txt");
        assert_eq!(second.next_cursor, None);
        let calls = fake.invocations();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].contains("--prefix dir/"), "{calls:?}");
        assert!(calls[0].contains("--limit 1"), "{calls:?}");
        assert!(calls[1].contains("--cursor dir/a.txt"), "{calls:?}");
    }

    #[tokio::test]
    async fn invalid_prefix_bails_before_spawning() {
        let fake = FakeCello::spawn();
        let error = r2_list(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "../",
            None,
            100,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("invalid prefix"));
        assert!(fake.invocations().is_empty());
    }

    /// A preview is a head for the record plus a get for the bytes.
    #[tokio::test]
    async fn get_returns_preview_and_content_type() {
        let fake = FakeCello::spawn();
        fake.write(
            "head.json",
            br#"{"key":"dir/a.txt","size":6,"etag":"\"abc\"","uploaded":1767225600000,"http":{"contentType":"text/plain"},"custom":{}}"#,
        );
        fake.write("body.bin", b"hello\n");
        let file = r2_get(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "dir/a.txt",
        )
        .await
        .unwrap();
        assert_eq!(file.size, 6);
        assert_eq!(file.content_type.as_deref(), Some("text/plain"));
        assert_eq!(file.text.as_deref(), Some("hello\n"));
        assert!(!file.truncated);
        let calls = fake.invocations();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(
            calls[0].starts_with(
                "r2 head uploads --bucket s3://noite/fleets/r2app --endpoint http://rustfs:9000 --json dir/a.txt"
            ),
            "{calls:?}"
        );
        assert!(
            calls[1].starts_with(
                "r2 get uploads --bucket s3://noite/fleets/r2app --endpoint http://rustfs:9000 --json dir/a.txt"
            ),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn get_reports_binary_bodies_as_no_text() {
        let fake = FakeCello::spawn();
        fake.write("head.json", br#"{"key":"bin.dat","size":3,"http":{}}"#);
        fake.write("body.bin", &[0xff, 0xfe, 0x00]);
        let file = r2_get(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "bin.dat",
        )
        .await
        .unwrap();
        assert_eq!(file.size, 3);
        assert_eq!(file.text, None);
        assert_eq!(file.content_type, None);
    }

    #[tokio::test]
    async fn raw_serves_bytes_and_refuses_over_the_cap() {
        let fake = FakeCello::spawn();
        fake.write(
            "head.json",
            br#"{"key":"logo.png","size":4,"http":{"contentType":"image/png"}}"#,
        );
        fake.write("body.bin", &[0x89, b'P', b'N', b'G']);
        let raw = r2_raw(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "logo.png",
            R2_RAW_CAP,
        )
        .await
        .unwrap();
        assert_eq!(raw.bytes, vec![0x89, b'P', b'N', b'G']);
        assert_eq!(raw.content_type.as_deref(), Some("image/png"));

        fake.write(
            "head.json",
            format!(
                r#"{{"key":"huge.bin","size":{},"http":{{}}}}"#,
                R2_RAW_CAP + 1
            )
            .as_bytes(),
        );
        let error = r2_raw(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "huge.bin",
            R2_RAW_CAP,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("object too large"));
        // The refused key never downloads: two heads and one get.
        assert_eq!(fake.invocations().len(), 3);
    }

    /// A missing key prints the not-found object on stdout with exit 1;
    /// the runner keeps the old `object not found` the service maps to
    /// 404, detected from the object's error field — the English stderr
    /// is gone from the matching entirely.
    #[tokio::test]
    async fn missing_keys_read_as_not_found() {
        let fake = FakeCello::spawn();
        fake.fail_next_stdout(br#"{"error":"not_found","bucket":"uploads","key":"gone.txt"}"#);
        let error = r2_get(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "gone.txt",
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("object not found"),
            "{error:#}"
        );
        fake.fail_next_stdout(br#"{"error":"not_found","bucket":"uploads","key":"gone.txt"}"#);
        let error = r2_raw(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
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
    /// the first 1500 bytes arrive (past the verdict window), then the
    /// idle deadline fires, the child is killed, and the stream ends.
    #[tokio::test]
    async fn stalled_stream_errors_and_kills_the_child() {
        use futures::StreamExt as _;
        use std::io::ErrorKind;
        let fake = FakeCello::spawn();
        fake.write("head.json", br#"{"key":"big.bin","size":2000,"http":{}}"#);
        fake.write("body.bin", &vec![b'x'; 2000]);
        fake.write("slow-get", b"30");
        let idle = std::time::Duration::from_millis(200);
        let mut streamed = r2_get_stream_with_idle(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "big.bin",
            R2_RAW_CAP,
            idle,
        )
        .await
        .expect("stream opens on the prompt head");
        assert_eq!(streamed.size, 2000);
        let first = streamed.stream.next().await.expect("item").expect("bytes");
        assert_eq!(first.len(), 1500, "prompt prefix streams first");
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

    /// Anything without the not-found error field still fails loudly: a
    /// stderr-only failure and a foreign error object both propagate
    /// instead of reading as absent.
    #[tokio::test]
    async fn non_not_found_failures_propagate() {
        let fake = FakeCello::spawn();
        fake.fail_next("Error: transport blew up");
        let error = r2_get(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "gone.txt",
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
        fake.fail_next_stdout(br#"{"error":"forbidden","bucket":"uploads","key":"gone.txt"}"#);
        let error = r2_get(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "uploads",
            "gone.txt",
        )
        .await
        .unwrap_err();
        assert!(
            !format!("{error:#}").contains("object not found"),
            "{error:#}"
        );
    }

    #[test]
    fn not_found_matches_the_error_field_only() {
        assert!(is_not_found(
            br#"{"error":"not_found","bucket":"uploads","key":"gone.txt"}"#
        ));
        assert!(!is_not_found(br#"{"error":"forbidden"}"#));
        assert!(!is_not_found(br#"{"bucket":"uploads"}"#));
        assert!(!is_not_found(b"Error: no object \"gone.txt\""));
        assert!(!is_not_found(b""));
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
    /// spawning Cello: `delete` is the variadic verb where a `--bucket`
    /// key would otherwise redirect the call onto another fleet bucket.
    #[tokio::test]
    async fn option_like_delete_keys_never_spawn() {
        let fake = FakeCello::spawn();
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
            let error = r2_delete_many(
                &fake.cfg(),
                &test_pool().await,
                test_store(&test_app()),
                "uploads",
                &keys,
            )
            .await
            .unwrap_err();
            assert!(format!("{error:#}").contains("invalid key"), "{error:#}");
        }
        assert!(fake.invocations().is_empty());
    }

    /// The bucket rides as Cello's first positional, so a dash-led bucket
    /// must fail closed with `invalid bucket` without spawning — on the
    /// verbs that never validated it at all.
    #[tokio::test]
    async fn option_like_buckets_never_spawn() {
        let fake = FakeCello::spawn();
        let error = r2_list(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "--bucket",
            "",
            None,
            100,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("invalid bucket"), "{error:#}");
        let error = r2_get(
            &fake.cfg(),
            &test_pool().await,
            test_store(&test_app()),
            "--endpoint",
            "a.txt",
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("invalid bucket"), "{error:#}");
        assert!(fake.invocations().is_empty());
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
        let fake = FakeCello::spawn();
        let pool = test_pool().await;
        fake.write("body.bin", b"payload");
        let source = fake.dir.join("body.bin");
        r2_put(
            &fake.cfg(),
            &pool,
            test_store(&test_app()),
            "uploads",
            "a.bin",
            Some("text/plain"),
            &source,
        )
        .await
        .expect("put");
        assert_eq!(intent::unsettled(&pool, "app-r2").await.expect("count"), 0);
        let calls = fake.invocations();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].starts_with("r2 put "), "{calls:?}");
        let completed =
            std::fs::read_to_string(fake.dir.join("completed.log")).expect("the fake ran the verb");
        assert!(completed.contains("put ok"), "{completed}");
        pool.close().await;
    }

    /// The delete path shares the arm/clear seam: a positive acknowledgement
    /// leaves no row behind.
    #[tokio::test]
    async fn acknowledged_delete_clears_its_durable_intent() {
        let fake = FakeCello::spawn();
        let pool = test_pool().await;
        let keys = vec!["a.bin".to_string()];
        let deleted = r2_delete_many(
            &fake.cfg(),
            &pool,
            test_store(&test_app()),
            "uploads",
            &keys,
        )
        .await
        .expect("delete");
        assert_eq!(deleted, 1);
        assert_eq!(intent::unsettled(&pool, "app-r2").await.expect("count"), 0);
        let calls = fake.invocations();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].starts_with("r2 delete "), "{calls:?}");
        let completed =
            std::fs::read_to_string(fake.dir.join("completed.log")).expect("the fake ran the verb");
        assert!(completed.contains("delete ok"), "{completed}");
        pool.close().await;
    }

    /// A child that did not definitively succeed keeps its row across a
    /// process/pool boundary: nothing about returning an error settles what
    /// the store may already have accepted.
    #[tokio::test]
    async fn uncertain_child_keeps_its_intent_across_pool_reopen() {
        let fake = FakeCello::spawn();
        let dir = crate::testutil::TempDir::new("noite-intent-reopen");
        let url = format!(
            "sqlite:{}?mode=rwc",
            dir.path().join("noite.sqlite").display()
        );
        let pool = crate::db::connect(&url).await.expect("file pool");
        seed_app(&pool, "app-r2", "r2app").await;
        fake.write("body.bin", b"payload");
        let source = fake.dir.join("body.bin");
        fake.fail_next("backend exploded");
        let error = r2_put(
            &fake.cfg(),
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
            format!("{error:#}").contains("backend exploded"),
            "{error:#}"
        );
        assert_eq!(
            intent::unsettled(&pool, "app-r2").await.expect("count"),
            1,
            "an uncertain child leaves its intent armed"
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
    /// seam: the child is never spawned and no intent is armed.
    #[tokio::test]
    async fn late_arm_after_a_committed_hold_refuses_before_spawn() {
        let fake = FakeCello::spawn();
        let pool = test_pool().await;
        crate::db::fence::begin(&pool, "app-r2", "f1", "key", "principal")
            .await
            .expect("fence row");
        fake.write("body.bin", b"payload");
        let source = fake.dir.join("body.bin");
        let error = r2_put(
            &fake.cfg(),
            &pool,
            test_store(&test_app()),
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
            fake.invocations().is_empty(),
            "a fenced arm must not spawn cello"
        );
        assert_eq!(intent::unsettled(&pool, "app-r2").await.expect("count"), 0);
        pool.close().await;
    }

    /// A retained row for project A never blocks a new mutation for project
    /// B, and B's own acknowledgement clears only B's row.
    #[tokio::test]
    async fn retained_intent_for_one_project_does_not_block_another() {
        let fake = FakeCello::spawn();
        let pool = test_pool().await;
        seed_app(&pool, "app-other", "other").await;
        let retained = intent::arm(&pool, "app-other", intent::Operation::Delete)
            .await
            .expect("retain A");
        fake.write("body.bin", b"payload");
        let source = fake.dir.join("body.bin");
        r2_put(
            &fake.cfg(),
            &pool,
            test_store(&test_app()),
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
        assert_eq!(fake.invocations().len(), 1);
        drop(retained);
        pool.close().await;
    }

    /// A spawn failure is a provable no-send: no child existed to write, so
    /// the intent is cleared rather than left blocking a future cutover.
    #[tokio::test]
    async fn unspawnable_child_is_a_provable_no_send_and_clears_its_intent() {
        let fake = FakeCello::spawn();
        let pool = test_pool().await;
        let mut cfg = fake.cfg();
        cfg.cello_bin = fake
            .dir
            .join("missing-cello")
            .to_string_lossy()
            .into_owned();
        fake.write("body.bin", b"payload");
        let source = fake.dir.join("body.bin");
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
        assert!(provably_not_sent(&error), "{error:#}");
        assert_eq!(
            intent::unsettled(&pool, "app-r2").await.expect("count"),
            0,
            "a child that never spawned cannot have written"
        );
        pool.close().await;
    }

    /// The argv builder keeps the bucket third (Cello reads it as the arg
    /// right after the verb), fleet/option args next, and user keys last —
    /// and an option-shaped bucket or key is refused, never placed.
    #[test]
    fn argv_orders_bucket_then_options_then_user_keys() {
        let fleet = [
            "--bucket",
            "s3://noite/fleets/a",
            "--endpoint",
            "http://s3:9000",
        ];
        let args = r2_argv("delete", "uploads", &["a.txt", "b/c.txt"], &[], &fleet).unwrap();
        assert_eq!(
            args,
            vec![
                "r2",
                "delete",
                "uploads",
                "--bucket",
                "s3://noite/fleets/a",
                "--endpoint",
                "http://s3:9000",
                "a.txt",
                "b/c.txt",
            ]
        );
        // The equals-form flag spelling has no meaning to Cello's parser,
        // but it still starts with a dash, so it must never reach the argv.
        for keys in [
            vec!["--endpoint=http://127.0.0.1:9"],
            vec!["a.txt", "--bucket", "s3://noite/fleets/other"],
        ] {
            let error = r2_argv("delete", "uploads", &keys, &[], &fleet).unwrap_err();
            assert!(format!("{error:#}").contains("invalid key"), "{error:#}");
        }
        let error = r2_argv("delete", "--bucket", &["a.txt"], &[], &fleet).unwrap_err();
        assert!(format!("{error:#}").contains("invalid bucket"), "{error:#}");
    }
}
