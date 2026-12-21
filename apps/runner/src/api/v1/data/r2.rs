//! Farol data plane: R2 (object storage).
//!
//! R2 listings, previews, streaming downloads, and spooled uploads against
//! the addressed target's bucket. Every call resolves the target through the
//! service gate first; downloads stream without buffering whole (the
//! transfer slot rides inside the body), uploads spool to disk before the
//! backend put. Bodies and responses stay here; the backend calls live in
//! [`crate::service::data::r2`].

use axum::{
    body::Body,
    extract::{Extension, Path, Query, Request, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures::{FutureExt as _, StreamExt as _};
use serde::Deserialize;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::data::storage as host_storage;
use crate::models::{App, Environment};
use crate::service::data as svc;
use crate::AppState;

use super::{DataError, MutationResult, R2Buckets, TargetQuery, UploadResult};

/// The download body's share of the transfer guard: dropping the stream —
/// client disconnect, cancel, or end — takes the guard out of the shared
/// slot at once, so the slot frees immediately and a later watchdog finds
/// `None` and never kills. Moving the state between polls does not drop.
pub(crate) struct SlotFreeOnDrop {
    shared: Arc<std::sync::Mutex<Option<svc::LaneGuard>>>,
}

impl Drop for SlotFreeOnDrop {
    fn drop(&mut self) {
        let _ = self.shared.lock().map(|mut slot| slot.take());
    }
}

/// A download [`Body`] whose transfer guard frees the moment the stream is
/// dropped: normal end, error, or a client that never reads again. The
/// watchdog only ever sees a guard for a stream that is still alive.
pub(crate) fn download_body_stream(
    shared: Arc<std::sync::Mutex<Option<svc::LaneGuard>>>,
    inner: futures::stream::BoxStream<'static, Result<bytes::Bytes, std::io::Error>>,
) -> Body {
    Body::from_stream(futures::stream::unfold(
        (SlotFreeOnDrop { shared }, inner),
        |(slot, mut inner)| async move {
            let item = futures::StreamExt::next(&mut inner).await?;
            Some((item, (slot, inner)))
        },
    ))
}

/// Default R2 listing page.
const R2_LIST_DEFAULT: u32 = 50;
/// Hard cap: one R2 listing page never carries more than this many objects.
const R2_LIST_MAX: u32 = 100;

/// `GET .../data/r2/{bucket}` listing page.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct R2ListQuery {
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

impl R2ListQuery {
    fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(R2_LIST_DEFAULT).clamp(1, R2_LIST_MAX) as usize
    }
}

/// `POST .../data/r2/{bucket}/delete` body: up to 100 keys in one call.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2DeleteManyBody {
    pub keys: Vec<String>,
}

/// A spool file that deletes itself on drop: any early return — a refused
/// upload, a failed put, a dropped handler — removes the partial file, so
/// slow uploads cannot fill the disk. The success path removes the file
/// explicitly after the put; dropping the guard then is a harmless no-op.
struct SpoolGuard {
    path: std::path::PathBuf,
}

impl SpoolGuard {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for SpoolGuard {
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).ok();
    }
}

/// Percent-encode one RFC 6266 `filename*` value: unreserved characters
/// pass through, everything else (including `/` and non-ASCII) encodes.
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `Content-Disposition` for a download: always `attachment`, an ASCII-only
/// `filename` fallback plus the RFC 6266 `filename*` carrying the real
/// name, so hostile objects download instead of executing in the dashboard
/// origin whatever their bytes claim to be.
fn content_disposition(filename: &str) -> String {
    // `filename` is attacker-controlled: `"` is flattened and `\` is RFC
    // 6266-escaped, so the quoted fallback cannot break out of its quotes
    // (the `filename*` form carries the exact name for honest clients).
    let fallback: String = filename
        .chars()
        .filter(|c| c.is_ascii() && !c.is_control())
        .collect::<String>()
        .replace('\\', "\\\\")
        .replace('"', "_");
    let fallback = if fallback.is_empty() {
        "object".to_string()
    } else {
        fallback
    };
    format!(
        "attachment; filename=\"{fallback}\"; filename*=UTF-8''{}",
        percent_encode(filename)
    )
}

pub async fn r2_buckets(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<R2Buckets, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.r2.read",
    )
    .await?;
    let mut buckets = svc::list(state, &resolved.app.id, resolved.env.as_ref())
        .await
        .map_err(svc::scrub_error)?
        .into_iter()
        .filter(|item| item.kind == "r2")
        .map(|item| item.name)
        .collect::<Vec<_>>();
    buckets.sort();
    Ok(R2Buckets { buckets })
}

/// One R2 folder page. Needs `project:data:read` on the addressed target.
#[allow(clippy::too_many_arguments)]
pub async fn r2_objects(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    prefix: Option<&str>,
    cursor: Option<&str>,
    limit: Option<u32>,
) -> Result<host_storage::r2::R2Preview, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.r2.read",
    )
    .await?;
    let bucket = svc::segment(bucket, "bucket")?;
    if !svc::r2::bucket_ok(bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    let prefix = match prefix.filter(|p| !p.trim().is_empty()) {
        None => String::new(),
        Some(p) => svc::segment(p, "prefix")?.to_string(),
    };
    if !svc::r2::prefix_ok(&prefix) {
        return Err(ApiError::bad("invalid prefix"));
    }
    let page = R2ListQuery {
        prefix: None,
        cursor: cursor.map(str::to_string),
        limit,
    };
    svc::r2::r2_list(
        state,
        &resolved.app.id,
        resolved.env.as_ref(),
        bucket,
        &prefix,
        page.cursor.as_deref(),
        page.effective_limit(),
    )
    .await
    .map_err(svc::scrub_error)
}

/// One R2 object's bounded text preview. Needs `project:data:read`.
pub async fn r2_object(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    key: &str,
) -> Result<host_storage::r2::R2File, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.r2.read",
    )
    .await?;
    let bucket = svc::segment(bucket, "bucket")?;
    let key = svc::segment(key, "key")?;
    if !svc::r2::bucket_ok(bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    if !svc::r2::key_ok(key) {
        return Err(ApiError::bad("invalid key"));
    }
    svc::r2::r2_get(state, &resolved.app.id, resolved.env.as_ref(), bucket, key)
        .await
        .map_err(svc::scrub_error)
}

/// The last path segment of a key with control characters stripped, never
/// empty: the display name downloads render.
fn safe_filename(key: &str) -> String {
    let base = key.rsplit('/').next().unwrap_or(key);
    let clean: String = base.chars().filter(|c| !c.is_control()).collect();
    if clean.is_empty() {
        "object".to_string()
    } else {
        clean
    }
}

/// Download one R2 object as a stream: always `attachment` with an RFC 6266
/// name pair, `nosniff`, and a sandboxed content policy, so a hostile object
/// opened from the dashboard origin downloads instead of executing in the
/// dashboard's origin. The bytes stream from the backend in chunks and are
/// never buffered whole; the transfer slot travels inside the body, so the
/// [`TRANSFER_CONCURRENCY`] lane covers the slow send. Serves up to the
/// larger of the default download cap and the configured upload cap, so an
/// uploaded object is always downloadable. Needs `project:data:read`.
pub async fn r2_download(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    key: &str,
) -> Response {
    let resolved = match svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.r2.read",
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(e) => return e.into_response(),
    };
    let bucket = match svc::segment(bucket, "bucket") {
        Ok(bucket) => bucket,
        Err(e) => return e.into_response(),
    };
    let key = match svc::segment(key, "key") {
        Ok(key) => key,
        Err(e) => return e.into_response(),
    };
    if !svc::r2::bucket_ok(bucket) {
        return ApiError::bad("invalid bucket").into_response();
    }
    if !svc::r2::key_ok(key) {
        return ApiError::bad("invalid key").into_response();
    }
    let guard = match svc::take_transfer_slot(&resolved.app.user_id) {
        Ok(guard) => guard,
        Err(e) => return e.into_response(),
    };
    let cap = (state.config.r2_upload_cap as i64).max(svc::r2::RAW_CAP);
    let streamed = match svc::r2::r2_raw_stream(
        state,
        &resolved.app.id,
        resolved.env.as_ref(),
        bucket,
        key,
        cap,
    )
    .await
    {
        Ok(streamed) => streamed,
        Err(e) => return svc::scrub_error(e).into_response(),
    };
    let content_type = streamed
        .content_type
        .filter(|v| header::HeaderValue::from_str(v).is_ok())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let filename = safe_filename(key);
    // The guard rides inside the body in a shared slot with a drop guard:
    // it frees when the send completes, when the client goes away, or
    // when the watchdog takes it — and the stream's drop kills the
    // backend child.
    let shared = Arc::new(std::sync::Mutex::new(Some(guard)));
    // Polling-independent deadline: a client that stops reading stops
    // hyper from polling, so no in-stream timer would ever fire. The
    // watchdog frees the slot and kills the backend after the deadline
    // regardless; a finished or dropped stream finds `None` and the
    // watchdog ends silently.
    svc::spawn_transfer_watchdog(
        shared.clone(),
        streamed.pid,
        svc::watchdog_deadline(streamed.size),
    );
    let body = download_body_stream(shared, streamed.stream);
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, content_disposition(&filename))
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", "sandbox")
        .header(header::CONTENT_LENGTH, streamed.size);
    // `Response::builder` only fails on invalid header values, all of which
    // are sanitized above; the fallback keeps a failed build fail-closed.
    match builder.body(body) {
        Ok(res) => res,
        Err(_) => ApiError::internal("download failed").into_response(),
    }
}

/// Why a body could not be spooled.
#[derive(Debug)]
enum SpoolError {
    TooLarge {
        cap: usize,
    },
    /// The body did not arrive within the spool deadline: the transfer slot
    /// is freed and the partial spool deleted by the caller.
    Stalled,
    Failed(String),
}

impl SpoolError {
    fn into_response(self) -> Response {
        match self {
            Self::TooLarge { cap } => (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("upload exceeds the {cap} byte cap"),
            )
                .into_response(),
            Self::Stalled => (
                StatusCode::REQUEST_TIMEOUT,
                "upload body stalled; retry with a faster connection",
            )
                .into_response(),
            Self::Failed(message) => ApiError::internal(message).into_response(),
        }
    }
}

/// Spool one request body to `dest`, refusing more than `cap` bytes. The
/// body streams chunk by chunk, so neither the dashboard nor the runner
/// holds a whole upload in memory; the partial spool is deleted by the
/// caller on refusal.
async fn spool_capped(body: Body, dest: &std::path::Path, cap: usize) -> Result<u64, SpoolError> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| SpoolError::Failed(format!("{e:#}")))?;
    let mut stream = body.into_data_stream();
    let mut written: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| SpoolError::Failed(format!("upload read: {e:#}")))?;
        written += chunk.len() as u64;
        if written > cap as u64 {
            return Err(SpoolError::TooLarge { cap });
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| SpoolError::Failed(format!("{e:#}")))?;
    }
    file.flush()
        .await
        .map_err(|e| SpoolError::Failed(format!("{e:#}")))?;
    Ok(written)
}

/// Write one R2 object (or a folder marker: a key ending in `/` with an
/// empty body). The body streams to a spool file under the route's own
/// streaming limit — the parent router's 64 KiB default never sees it, because
/// the handler consumes the [`Body`] directly — then through `cello r2 put`
/// exactly as a Worker's `env.BUCKET.put()` writes it. Needs
/// `project:data:write`. The spool, the put, and the whole
/// `attempted`/`ok`/`failed` audit lifecycle run in a spawned task that
/// always completes — even if the handler is dropped mid-flight — so there
/// is no window where a dropped wait leaves `attempted` without a terminal
/// row, and the [`SpoolGuard`] inside the task removes the spool on every
/// path. The lane sheds with 503 `transfer_busy` past
/// [`TRANSFER_CONCURRENCY`].
#[allow(clippy::too_many_arguments)]
pub async fn r2_upload(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    key: &str,
    content_type: Option<&str>,
    body: Body,
) -> Response {
    let resolved = match svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.r2.put",
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(e) => return e.into_response(),
    };
    let bucket = match svc::segment(bucket, "bucket") {
        Ok(bucket) => bucket.to_string(),
        Err(e) => return e.into_response(),
    };
    let key = match svc::segment(key, "key") {
        Ok(key) => key.to_string(),
        Err(e) => return e.into_response(),
    };
    if !svc::r2::bucket_ok(&bucket) {
        return ApiError::bad("invalid bucket").into_response();
    }
    if !svc::r2::key_ok(&key) {
        return ApiError::bad("invalid key").into_response();
    }
    let content_type = match content_type {
        Some(value) if !svc::r2::header_ok(value) => {
            return ApiError::bad("invalid content type").into_response();
        }
        value => value.map(str::to_string),
    };
    let guard = match svc::take_transfer_slot(&resolved.app.user_id) {
        Ok(guard) => guard,
        Err(e) => return e.into_response(),
    };
    upload_inner(
        state,
        access,
        resolved.app,
        resolved.env,
        resolved.target_id,
        bucket,
        key,
        content_type,
        body,
        UPLOAD_SPOOL_TIMEOUT,
        guard,
    )
    .await
}

/// Client-wait budget for spooling one upload body: a trickling client is
/// cut here instead of holding its transfer slot past the edge timeout.
/// Short of the upload cap, because the put itself still needs headroom.
const UPLOAD_SPOOL_TIMEOUT: Duration = Duration::from_secs(120);

#[allow(clippy::too_many_arguments)]
async fn upload_inner(
    state: &AppState,
    access: &Access,
    app: App,
    env: Option<Environment>,
    target_id: Option<String>,
    bucket: String,
    key: String,
    content_type: Option<String>,
    body: Body,
    spool_timeout: Duration,
    guard: svc::LaneGuard,
) -> Response {
    if let Err(e) = crate::service::fence::require_writable(&state.pool, &app.id).await {
        return e.into_response();
    }
    let cap = state.config.r2_upload_cap;
    let pool = state.pool.clone();
    let access = access.clone();
    let state = state.clone();
    let project = app.id.clone();
    let dir = svc::r2::spool_dir(&state);
    let res_key = key.clone();
    let task = tokio::spawn(async move {
        let _guard = guard;
        svc::scope::audit_data(
            &pool,
            &access,
            "data.r2.put",
            &project,
            target_id.as_deref(),
            "attempted",
        )
        .await;
        let outcome: Result<u64, Response> = async {
            // A teardown that landed after resolve refuses before anything
            // spools, so a marked environment never even stages bytes. No
            // guard is held across the spool (up to the client-wait budget):
            // the decisive check runs again under the guard around the put.
            svc::env_live_check(&state.procs, &state.pool, &app.id, env.as_ref())
                .await
                .map_err(|e| e.into_response())?;
            if let Err(e) = tokio::fs::create_dir_all(&dir).await {
                tracing::warn!(error = %e, "project data: spool dir unavailable");
                return Err(ApiError::internal("data store unavailable").into_response());
            }
            let dest = dir.join(format!("{}-{}", app.slug, uuid::Uuid::new_v4()));
            // Owned by the task: a dropped handler no longer strands the
            // spool, and every early return below still deletes it. The
            // spool read has its own deadline: a trickling client is cut
            // here with a failed audit instead of holding the slot.
            let _spool_guard = SpoolGuard::new(dest.clone());
            let bytes =
                match tokio::time::timeout(spool_timeout, spool_capped(body, &dest, cap)).await {
                    Ok(Ok(bytes)) => bytes,
                    Ok(Err(error)) => return Err(error.into_response()),
                    Err(_) => return Err(SpoolError::Stalled.into_response()),
                };
            // The guards are taken only around the backend put: holding them
            // across the whole spool would stall a queued teardown for the
            // client-wait budget. The mutation gate re-reads the fence at this
            // boundary, so an upload the fence admitted before the row but
            // that reached here after certification refuses without writing.
            // It is an owned guard inside this spawned task: a dropped caller
            // no longer releases certification while the put is still live.
            let _mutation = crate::service::mutation_gate::acquire(&state.pool, &app.id)
                .await
                .map_err(|e| e.into_response())?;
            // R2 takes no slug lock, so the environment lock alone orders the
            // put against the wipe. Mutation gate first, environment lock
            // second; teardown takes no gate, so the orders cannot deadlock.
            let _live = svc::live_env_guard(&state.procs, &state.pool, &app.id, env.as_ref())
                .await
                .map_err(|e| e.into_response())?;
            let stored = AssertUnwindSafe(svc::r2::put_object(
                &state,
                &app.id,
                env.as_ref(),
                &bucket,
                &key,
                content_type.as_deref(),
                &dest,
            ))
            .catch_unwind()
            .await
            .map_err(|_| ApiError::internal("data mutation task failed"))
            .and_then(|inner| inner)
            .map_err(svc::scrub_error);
            let _ = tokio::fs::remove_file(&dest).await;
            match stored {
                Ok(()) => Ok(bytes),
                Err(e) => Err(e.into_response()),
            }
        }
        .await;
        let word = if outcome.is_ok() { "ok" } else { "failed" };
        svc::scope::audit_data(
            &pool,
            &access,
            "data.r2.put",
            &project,
            target_id.as_deref(),
            word,
        )
        .await;
        outcome
    });
    match task.await {
        Ok(Ok(bytes)) => (
            StatusCode::OK,
            Json(UploadResult {
                ok: true,
                key: res_key,
                bytes,
            }),
        )
            .into_response(),
        Ok(Err(res)) => res,
        Err(_) => ApiError::internal("data mutation task failed").into_response(),
    }
}

/// Delete one R2 object. Needs `project:data:write`; the
/// `attempted`/`ok`/`failed` audit lifecycle always completes, even if the
/// handler is dropped mid-flight.
pub async fn r2_delete(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    key: &str,
) -> Result<MutationResult, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.r2.delete",
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let bucket = svc::segment(bucket, "bucket")?.to_string();
    let key = svc::segment(key, "key")?.to_string();
    if !svc::r2::bucket_ok(&bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    if !svc::r2::key_ok(&key) {
        return Err(ApiError::bad("invalid key"));
    }
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    svc::run_mutation(
        state,
        access,
        "data.r2.delete",
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let deleted = svc::r2::r2_delete_many(
                &task_state,
                &task_app.id,
                task_env.as_ref(),
                &bucket,
                std::slice::from_ref(&key),
            )
            .await
            .map_err(svc::scrub_error)?;
            Ok(MutationResult {
                ok: true,
                deleted: deleted as u64,
            })
        },
    )
    .await
}

/// Delete up to 100 R2 objects in one call. Needs `project:data:write`; the
/// `attempted`/`ok`/`failed` audit lifecycle always completes, even if the
/// handler is dropped mid-flight.
pub async fn r2_delete_many(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    bucket: &str,
    keys: Vec<String>,
) -> Result<MutationResult, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.r2.delete",
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let bucket = svc::segment(bucket, "bucket")?.to_string();
    if !svc::r2::bucket_ok(&bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    if keys.is_empty() || keys.len() > svc::r2::DELETE_LIMIT {
        return Err(ApiError::bad("1 to 100 keys per call"));
    }
    let mut clean = Vec::with_capacity(keys.len());
    for key in &keys {
        let key = svc::segment(key, "key")?;
        if !svc::r2::key_ok(key) {
            return Err(ApiError::bad("invalid key"));
        }
        clean.push(key.to_string());
    }
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    svc::run_mutation(
        state,
        access,
        "data.r2.delete",
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let deleted = svc::r2::r2_delete_many(
                &task_state,
                &task_app.id,
                task_env.as_ref(),
                &bucket,
                &clean,
            )
            .await
            .map_err(svc::scrub_error)?;
            Ok(MutationResult {
                ok: true,
                deleted: deleted as u64,
            })
        },
    )
    .await
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/r2",
    params(("project_id" = String, Path, description = "Project id"), TargetQuery),
    responses((status = 200, description = "R2 buckets bound in the deployed config", body = R2Buckets), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn list_buckets_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<R2Buckets>, ApiError> {
    r2_buckets(&state, &access, &project_id, query.target.as_deref())
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/r2/{bucket}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        R2ListQuery,
        TargetQuery
    ),
    responses((status = 200, description = "One R2 folder page", body = host_storage::r2::R2Preview), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn list_objects_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(list): Query<R2ListQuery>,
) -> Result<Json<host_storage::r2::R2Preview>, ApiError> {
    // Axum fills both `Query` extractors from the same query string: `target`
    // pins the grant boundary, the rest pages the folder.
    r2_objects(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        list.prefix.as_deref(),
        list.cursor.as_deref(),
        list.limit,
    )
    .await
    .map(Json)
}

#[derive(Debug, Deserialize)]
pub(crate) struct ObjectQuery {
    key: String,
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/r2/{bucket}/object",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        ("key" = String, Query, description = "Object key"),
        TargetQuery
    ),
    responses((status = 200, description = "One R2 object's bounded text preview", body = host_storage::r2::R2File), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn get_object_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(object): Query<ObjectQuery>,
) -> Result<Json<host_storage::r2::R2File>, ApiError> {
    r2_object(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        &object.key,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/r2/{bucket}/object/raw",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        ("key" = String, Query, description = "Object key"),
        TargetQuery
    ),
    responses((status = 200, description = "Object bytes as an attachment download"), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn download_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(object): Query<ObjectQuery>,
) -> Response {
    r2_download(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        &object.key,
    )
    .await
}

#[utoipa::path(
    put,
    path = "/api/v1/projects/{project_id}/data/r2/{bucket}/object",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        ("key" = String, Query, description = "Object key"),
        TargetQuery
    ),
    responses((status = 200, description = "R2 upload outcome", body = UploadResult), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn upload_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(object): Query<ObjectQuery>,
    request: Request,
) -> Response {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = request.into_body();
    r2_upload(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        &object.key,
        content_type.as_deref(),
        body,
    )
    .await
}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{project_id}/data/r2/{bucket}/object",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        ("key" = String, Query, description = "Object key"),
        TargetQuery
    ),
    responses((status = 200, description = "R2 delete outcome", body = MutationResult), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn delete_object_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Query(object): Query<ObjectQuery>,
) -> Result<Json<MutationResult>, ApiError> {
    r2_delete(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        &object.key,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/r2/{bucket}/delete",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("bucket" = String, Path, description = "R2 bucket binding"),
        TargetQuery
    ),
    request_body = R2DeleteManyBody,
    responses((status = 200, description = "R2 multi-delete outcome", body = MutationResult), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn delete_many_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, bucket)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<R2DeleteManyBody>,
) -> Result<Json<MutationResult>, ApiError> {
    r2_delete_many(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &bucket,
        body.keys,
    )
    .await
    .map(Json)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority;
    use crate::authority::Scope;
    use crate::host::exec;
    use crate::service::data::{spawn_transfer_watchdog, take_transfer_slot, TRANSFER_PER_OWNER};
    use crate::service::mutation_gate::test_gate::{self, Stage};
    use axum::body::Body;
    use axum::http::StatusCode;

    #[tokio::test]
    async fn upload_refuses_after_teardown_began_and_writes_nothing() {
        let _serial = LANE_SERIAL.lock().await;
        let (harness, app, _production, preview) = harness_with_targets().await;
        let env = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        crate::fleet::supervisor::mark_env_teardown(&harness.state.procs, &env.id).await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let guard = take_transfer_slot("owner-teardown").expect("slot");
        let res = upload_inner(
            &harness.state,
            &access,
            app.clone(),
            Some(env),
            Some(preview),
            "files".to_string(),
            "torn.bin".to_string(),
            None,
            Body::from("doomed"),
            Duration::from_millis(2000),
            guard,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        // `attempted` then `failed`: no `ok`, no backend write, no spool
        // left behind — the teardown wins the race by refusal.
        let outcomes: Vec<String> = sqlx::query_scalar(
            "SELECT outcome FROM audit_log WHERE action = 'data.r2.put' ORDER BY rowid",
        )
        .fetch_all(&harness.state.pool)
        .await
        .expect("audit rows");
        assert_eq!(
            outcomes,
            vec!["attempted".to_string(), "failed".to_string()]
        );
        let dir = exec::work_root(&harness.state.config).join("r2-upload");
        let leftovers = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(leftovers, 0, "no spool staged for a torn-down target");
        harness.finish().await;
    }

    #[tokio::test]
    async fn admitted_upload_keeps_certification_pending_until_it_drains() {
        let _serial = LANE_SERIAL.lock().await;
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        fake.hold();
        let h = Harness::new().await;
        let app = seed_owned_app(&h.state.pool, "drain-upload", "drain-upload-owner", 31100).await;
        fake.point_app(&h.state.pool, &app).await;
        crate::fleet::supervisor::test_insert_child(
            &h.state.procs,
            &app.slug,
            drain_child().await,
            true,
        )
        .await;
        let access = grant_access(
            &h.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let admin = grant_access(
            &h.state.pool,
            &[Scope::InstanceState],
            authority::Resource::Instance,
        )
        .await;
        let watch = test_gate::arm(&app.id, Stage::Watch).await;

        let state = h.state.clone();
        let task_access = access.clone();
        let task_app = app.clone();
        let uploader = tokio::spawn(async move {
            let slot = take_transfer_slot("drain-upload-owner").expect("transfer slot");
            upload_inner(
                &state,
                &task_access,
                task_app,
                None,
                None,
                "files".to_string(),
                "object.bin".to_string(),
                None,
                Body::from("payload"),
                Duration::from_secs(5),
                slot,
            )
            .await
        });
        // The backend call is blocked inside `PUT /r2/put`; dropping the
        // caller's wait must not release the guard that spans it.
        fake.wait_held().await;
        uploader.abort();
        assert!(uploader.await.expect_err("caller cancelled").is_cancelled());

        match quiesce_or_panic(&h, &admin, &app.id, "drain-upload").await {
            crate::service::fence::QuiesceOutcome::Pending(receipt) => {
                assert_eq!(receipt.code.as_deref(), Some("fence_pending"));
                assert_eq!(receipt.process, "blocked", "{}", receipt.detail);
                assert_eq!(receipt.durability, "unverified");
            }
            _ => panic!("an admitted upload must keep certification pending"),
        }
        let row = crate::db::fence::get(&h.state.pool, &app.id)
            .await
            .expect("fence read")
            .expect("fence row");
        assert_eq!(row.state, "quiescing", "nothing was certified early");

        fake.release();
        watch.finished.notified().await;
        let log = fake.log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].starts_with("PUT /_cello/admin/v1/r2/put"), "{log:?}");
        assert_eq!(
            fake.r2_get_bytes("files", "object.bin"),
            Some(b"payload".to_vec())
        );

        match quiesce_or_panic(&h, &admin, &app.id, "drain-upload").await {
            crate::service::fence::QuiesceOutcome::Quiesced(receipt) => {
                assert_eq!(receipt.state, "quiesced");
                assert_eq!(receipt.durability, "certified");
            }
            _ => panic!("the retry must certify after the mutation drained"),
        }
        test_gate::clear(&app.id).await;
        h.finish().await;
    }

    #[tokio::test]
    async fn admitted_dashboard_upload_drains_after_caller_cancel() {
        let _serial = LANE_SERIAL.lock().await;
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        fake.hold();
        let h = Harness::new().await;
        let app = seed_owned_app(&h.state.pool, "drain-legacy", "drain-legacy-owner", 31140).await;
        fake.point_app(&h.state.pool, &app).await;
        crate::fleet::supervisor::test_insert_child(
            &h.state.procs,
            &app.slug,
            drain_child().await,
            true,
        )
        .await;
        let admin = grant_access(
            &h.state.pool,
            &[Scope::InstanceState],
            authority::Resource::Instance,
        )
        .await;
        let watch = test_gate::arm(&app.id, Stage::Watch).await;

        let router = h.router.clone();
        let request = axum::http::Request::builder()
            .method("PUT")
            .uri(format!(
                "/v1/apps/{}/storage/r2/assets/object?key=object.bin",
                app.id
            ))
            .header(
                "authorization",
                format!("Bearer {}", crate::api::tests::TOKEN),
            )
            .header("content-type", "application/octet-stream")
            .body(Body::from("payload"))
            .expect("request");
        let putter = tokio::spawn(async move {
            use tower::ServiceExt;
            router.oneshot(request).await
        });
        fake.wait_held().await;
        putter.abort();
        assert!(putter.await.expect_err("caller cancelled").is_cancelled());

        match quiesce_or_panic(&h, &admin, &app.id, "drain-legacy").await {
            crate::service::fence::QuiesceOutcome::Pending(receipt) => {
                assert_eq!(receipt.code.as_deref(), Some("fence_pending"));
                assert_eq!(receipt.process, "blocked", "{}", receipt.detail);
            }
            _ => panic!("an admitted dashboard upload must keep certification pending"),
        }
        let row = crate::db::fence::get(&h.state.pool, &app.id)
            .await
            .expect("fence read")
            .expect("fence row");
        assert_eq!(row.state, "quiescing");

        fake.release();
        watch.finished.notified().await;
        let log = fake.log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].starts_with("PUT /_cello/admin/v1/r2/put"), "{log:?}");
        assert_eq!(
            fake.r2_get_bytes("assets", "object.bin"),
            Some(b"payload".to_vec())
        );
        match quiesce_or_panic(&h, &admin, &app.id, "drain-legacy").await {
            crate::service::fence::QuiesceOutcome::Quiesced(receipt) => {
                assert_eq!(receipt.durability, "certified");
            }
            _ => panic!("the retry must certify after the upload drained"),
        }
        test_gate::clear(&app.id).await;
        h.finish().await;
    }

    #[tokio::test]
    async fn admitted_delete_keeps_certification_pending_until_it_drains() {
        let _serial = LANE_SERIAL.lock().await;
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        fake.hold();
        let h = Harness::new().await;
        let app = seed_owned_app(&h.state.pool, "drain-delete", "drain-delete-owner", 31110).await;
        fake.point_app(&h.state.pool, &app).await;
        crate::fleet::supervisor::test_insert_child(
            &h.state.procs,
            &app.slug,
            drain_child().await,
            true,
        )
        .await;
        let access = grant_access(
            &h.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let admin = grant_access(
            &h.state.pool,
            &[Scope::InstanceState],
            authority::Resource::Instance,
        )
        .await;
        let watch = test_gate::arm(&app.id, Stage::Watch).await;

        let state = h.state.clone();
        let task_access = access.clone();
        let project = app.id.clone();
        let deleter = tokio::spawn(async move {
            r2_delete(&state, &task_access, &project, None, "files", "object.bin").await
        });
        fake.wait_held().await;
        deleter.abort();
        assert!(deleter.await.expect_err("caller cancelled").is_cancelled());

        match quiesce_or_panic(&h, &admin, &app.id, "drain-delete").await {
            crate::service::fence::QuiesceOutcome::Pending(receipt) => {
                assert_eq!(receipt.code.as_deref(), Some("fence_pending"));
                assert_eq!(receipt.process, "blocked", "{}", receipt.detail);
            }
            _ => panic!("an admitted delete must keep certification pending"),
        }
        let row = crate::db::fence::get(&h.state.pool, &app.id)
            .await
            .expect("fence read")
            .expect("fence row");
        assert_eq!(row.state, "quiescing");

        fake.release();
        watch.finished.notified().await;
        let log = fake.log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with("POST /_cello/admin/v1/r2/delete"),
            "{log:?}"
        );
        let deletes = fake.bodies("/_cello/admin/v1/r2/delete");
        assert_eq!(deletes.len(), 1);
        let sent: serde_json::Value = serde_json::from_str(&deletes[0]).expect("delete body");
        assert_eq!(sent["bucket"], "files");
        assert_eq!(sent["keys"], serde_json::json!(["object.bin"]));

        match quiesce_or_panic(&h, &admin, &app.id, "drain-delete").await {
            crate::service::fence::QuiesceOutcome::Quiesced(receipt) => {
                assert_eq!(receipt.durability, "certified");
            }
            _ => panic!("the retry must certify after the delete drained"),
        }
        test_gate::clear(&app.id).await;
        h.finish().await;
    }

    #[tokio::test]
    async fn spooled_request_is_refused_at_the_post_fence_boundary() {
        let _serial = LANE_SERIAL.lock().await;
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        let h = Harness::new().await;
        let app = seed_owned_app(&h.state.pool, "post-fence", "post-fence-owner", 31120).await;
        fake.point_app(&h.state.pool, &app).await;
        let other =
            seed_owned_app(&h.state.pool, "post-fence-other", "post-fence-other", 31130).await;
        crate::fleet::supervisor::test_insert_child(
            &h.state.procs,
            &app.slug,
            drain_child().await,
            true,
        )
        .await;
        let access = grant_access(
            &h.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let admin = grant_access(
            &h.state.pool,
            &[Scope::InstanceState],
            authority::Resource::Instance,
        )
        .await;
        // Paused after its admission check (which passed), before the gate.
        let gate = test_gate::arm(&app.id, Stage::BeforeRead).await;

        let state = h.state.clone();
        let task_access = access.clone();
        let task_app = app.clone();
        let uploader = tokio::spawn(async move {
            let slot = take_transfer_slot("post-fence-owner").expect("transfer slot");
            upload_inner(
                &state,
                &task_access,
                task_app,
                None,
                None,
                "files".to_string(),
                "object.bin".to_string(),
                None,
                Body::from("payload"),
                Duration::from_secs(5),
                slot,
            )
            .await
        });
        gate.entered.notified().await;

        let fence_id = match quiesce_or_panic(&h, &admin, &app.id, "post-fence").await {
            crate::service::fence::QuiesceOutcome::Quiesced(receipt) => {
                assert_eq!(receipt.state, "quiesced");
                receipt.fence_id
            }
            _ => panic!("no mutation held the gate; certification must win"),
        };
        // A different project is untouched by this project's fence and gate.
        let other_guard = crate::service::mutation_gate::acquire(&h.state.pool, &other.id)
            .await
            .expect("another project is unaffected");
        drop(other_guard);

        gate.release.notify_one();
        let response = uploader.await.expect("upload task");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        let error: serde_json::Value = serde_json::from_slice(&body).expect("json error");
        assert_eq!(error["code"], "project_quiesced");
        let outcomes: Vec<String> = sqlx::query_scalar(
            "SELECT outcome FROM audit_log WHERE action = 'data.r2.put' ORDER BY rowid",
        )
        .fetch_all(&h.state.pool)
        .await
        .expect("audit rows");
        assert_eq!(
            outcomes,
            vec!["attempted".to_string(), "failed".to_string()]
        );
        assert!(
            fake.log().is_empty(),
            "a post-fence request must not reach the fleet: {:?}",
            fake.log()
        );

        test_gate::clear(&app.id).await;
        crate::service::fence::resume(&h.state, &admin, &app.id, &fence_id)
            .await
            .expect("resume");
        let after = crate::service::mutation_gate::acquire(&h.state.pool, &app.id).await;
        assert!(after.is_ok(), "a mutation after resume must be admitted");
        drop(after);
        h.finish().await;
    }

    /// A definitive child success clears the durable intent and lets the
    /// next quiesce certify (the restart-durable half adds no false block).
    #[tokio::test]
    async fn acknowledged_upload_clears_its_intent_and_allows_certification() {
        let _serial = LANE_SERIAL.lock().await;
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        let h = Harness::new().await;
        let app = seed_owned_app(
            &h.state.pool,
            "intent-success",
            "intent-success-owner",
            31220,
        )
        .await;
        fake.point_app(&h.state.pool, &app).await;
        crate::fleet::supervisor::test_insert_child(
            &h.state.procs,
            &app.slug,
            drain_child().await,
            true,
        )
        .await;
        let access = grant_access(
            &h.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let admin = grant_access(
            &h.state.pool,
            &[Scope::InstanceState],
            authority::Resource::Instance,
        )
        .await;

        let state = h.state.clone();
        let task_access = access.clone();
        let task_app = app.clone();
        let uploader = tokio::spawn(async move {
            let slot = take_transfer_slot("intent-success-owner").expect("transfer slot");
            upload_inner(
                &state,
                &task_access,
                task_app,
                None,
                None,
                "files".to_string(),
                "object.bin".to_string(),
                None,
                Body::from("payload"),
                Duration::from_secs(5),
                slot,
            )
            .await
        });
        let response = uploader.await.expect("upload task");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            crate::db::intent::unsettled(&h.state.pool, &app.id)
                .await
                .expect("count"),
            0,
            "a positive acknowledgement clears its intent"
        );
        let log = fake.log();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].starts_with("PUT /_cello/admin/v1/r2/put"), "{log:?}");

        match quiesce_or_panic(&h, &admin, &app.id, "intent-success").await {
            crate::service::fence::QuiesceOutcome::Quiesced(receipt) => {
                assert_eq!(receipt.durability, "certified");
            }
            _ => panic!("an acknowledged upload must allow certification"),
        }
        h.finish().await;
    }

    /// An intent whose remote outcome was never definitively acknowledged
    /// keeps the fence pending with an operator-safe count, survives resume,
    /// and still blocks a later quiesce. A new normal mutation is independent
    /// and clears only its own row.
    #[tokio::test]
    async fn unsettled_intent_keeps_certification_pending_and_resume_preserves_it() {
        let _serial = LANE_SERIAL.lock().await;
        let fake = crate::data::storage::fake_admin::FakeAdmin::new();
        let h = Harness::new().await;
        let app = seed_owned_app(
            &h.state.pool,
            "intent-pending",
            "intent-pending-owner",
            31240,
        )
        .await;
        fake.point_app(&h.state.pool, &app).await;
        let access = grant_access(
            &h.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let admin = grant_access(
            &h.state.pool,
            &[Scope::InstanceState],
            authority::Resource::Instance,
        )
        .await;
        // A backend boundary whose result is not a definitive success: the
        // fake reports a backend failure, so the row must remain armed.
        fake.fail_next(500, "backend exploded");
        let slot = take_transfer_slot("intent-pending-owner").expect("transfer slot");
        let response = upload_inner(
            &h.state,
            &access,
            app.clone(),
            None,
            None,
            "files".to_string(),
            "uncertain.bin".to_string(),
            None,
            Body::from("payload"),
            Duration::from_secs(5),
            slot,
        )
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            crate::db::intent::unsettled(&h.state.pool, &app.id)
                .await
                .expect("count"),
            1,
            "an uncertain child leaves its intent armed"
        );

        let fence_id = match quiesce_or_panic(&h, &admin, &app.id, "intent-pending-1").await {
            crate::service::fence::QuiesceOutcome::Pending(receipt) => {
                assert_eq!(receipt.code.as_deref(), Some("fence_pending"));
                assert_eq!(receipt.process, "blocked", "{}", receipt.detail);
                assert_eq!(receipt.durability, "unverified");
                assert!(receipt.retryable);
                assert!(
                    receipt.detail.contains("1 R2 mutation intent"),
                    "{}",
                    receipt.detail
                );
                receipt.fence_id
            }
            _ => panic!("an unsettled intent must keep certification pending"),
        };
        let row = crate::db::fence::get(&h.state.pool, &app.id)
            .await
            .expect("fence read")
            .expect("fence row");
        assert_eq!(row.state, "quiescing");

        crate::service::fence::resume(&h.state, &admin, &app.id, &fence_id)
            .await
            .expect("resume restores service");
        assert_eq!(
            crate::db::intent::unsettled(&h.state.pool, &app.id)
                .await
                .expect("count"),
            1,
            "resume never clears uncertain work"
        );

        let state = h.state.clone();
        let task_access = access.clone();
        let task_app = app.clone();
        let uploader = tokio::spawn(async move {
            let slot = take_transfer_slot("intent-pending-owner").expect("transfer slot");
            upload_inner(
                &state,
                &task_access,
                task_app,
                None,
                None,
                "files".to_string(),
                "after-resume.bin".to_string(),
                None,
                Body::from("payload"),
                Duration::from_secs(5),
                slot,
            )
            .await
        });
        let response = uploader.await.expect("upload task");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a new mutation is admitted after resume"
        );
        assert_eq!(
            crate::db::intent::unsettled(&h.state.pool, &app.id)
                .await
                .expect("count"),
            1,
            "the new success clears only its own intent"
        );

        match quiesce_or_panic(&h, &admin, &app.id, "intent-pending-2").await {
            crate::service::fence::QuiesceOutcome::Pending(receipt) => {
                assert_eq!(receipt.code.as_deref(), Some("fence_pending"));
                assert!(
                    receipt.detail.contains("1 R2 mutation intent"),
                    "{}",
                    receipt.detail
                );
            }
            _ => panic!("the retained intent must still block a later quiesce"),
        }
        h.finish().await;
    }

    #[test]
    fn upload_spool_streams_under_a_cap() {
        let dir =
            std::env::temp_dir().join(format!("noite-farol-data-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let dest = dir.join("spool");
        let body = Body::from("0123456789");
        let bytes = tokio_test_block_on(spool_capped(body, &dest, 10)).expect("fits");
        assert_eq!(bytes, 10);
        assert_eq!(std::fs::read(&dest).expect("spool"), b"0123456789");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn upload_spool_refuses_past_the_cap() {
        let dir =
            std::env::temp_dir().join(format!("noite-farol-data-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let dest = dir.join("spool");
        let body = Body::from("0123456789abcdef");
        let err = tokio_test_block_on(spool_capped(body, &dest, 10)).expect_err("over cap");
        assert!(matches!(err, SpoolError::TooLarge { cap: 10 }));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dropped_spool_guard_removes_the_partial_file() {
        let dir =
            std::env::temp_dir().join(format!("noite-farol-data-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let dest = dir.join("partial.bin");
        std::fs::write(&dest, b"partial").expect("spool");
        drop(SpoolGuard::new(dest.clone()));
        assert!(!dest.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn download_disposition_is_rfc_6266() {
        let header = content_disposition("laporan Q1 ✓.pdf");
        assert!(header.starts_with("attachment; "), "{header}");
        assert!(
            header.contains("filename*=UTF-8''laporan%20Q1%20%E2%9C%93.pdf"),
            "{header}"
        );
        assert!(!header.contains('✓'), "{header}");
        // A backslash is RFC 6266-escaped and a quote flattened, so the
        // quoted fallback cannot break out of its quotes.
        let hostile = content_disposition("a\\b\".txt");
        assert!(hostile.contains("filename=\"a\\\\b_.txt\""), "{hostile}");
    }

    #[test]
    fn download_filename_is_header_safe() {
        assert_eq!(safe_filename("a/b/c.png"), "c.png");
        assert_eq!(safe_filename(""), "object");
        assert_eq!(safe_filename("/"), "object");
        assert_eq!(safe_filename("a\x00b"), "ab");
        // Quotes and non-ASCII survive here — the RFC 6266 pair in
        // the disposition header carries them safely.
        assert_eq!(safe_filename("evil\".txt"), "evil\".txt");
    }

    #[tokio::test]
    async fn denied_upload_and_download_stop_before_any_backend_work() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        // project:read is not a data scope: both handlers refuse before the
        // spool directory, cello, or the store is touched.
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let spool = exec::work_root(&harness.state.config).join("r2-upload");
        let before = std::fs::read_dir(&spool).map(|d| d.count()).unwrap_or(0);
        let res = r2_upload(
            &harness.state,
            &reader,
            &app.id,
            None,
            "files",
            "a.txt",
            Some("text/plain"),
            Body::from("hello"),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let after = std::fs::read_dir(&spool).map(|d| d.count()).unwrap_or(0);
        assert_eq!(before, after);
        let res = r2_download(&harness.state, &reader, &app.id, None, "files", "a.txt").await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        harness.finish().await;
    }

    #[tokio::test]
    async fn transfer_lane_sheds_with_503() {
        let _serial = LANE_SERIAL.lock().await;
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // One owner holds its whole share (2): a third transfer for the
        // same owner sheds, while a second owner still gets a slot.
        let mut held = Vec::new();
        for _ in 0..TRANSFER_PER_OWNER {
            held.push(take_transfer_slot("owner-a").expect("share slot"));
        }
        assert!(take_transfer_slot("owner-a").is_err(), "owner share sheds");
        assert!(
            take_transfer_slot("owner-b").is_ok(),
            "a second owner still gets a slot"
        );
        // Fill the global lane across owners: the next owner sheds on
        // the global cap, and the download reports it before any backend
        // is touched (no cello in tests — the gate must fire first).
        for project in ["p3", "p4", "p5"] {
            for _ in 0..TRANSFER_PER_OWNER {
                held.push(take_transfer_slot(project).expect("global slot"));
            }
        }
        let res = r2_download(&harness.state, &reader, &app.id, None, "files", "a.txt").await;
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(res.headers()["retry-after"], "5");
        let body = axum::body::to_bytes(res.into_body(), 1024)
            .await
            .expect("body");
        let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(json["code"], "transfer_busy");
        // Dropping every guard frees both the global and the per-project
        // counts: the lane is fully reusable afterwards.
        drop(held);
        assert!(take_transfer_slot("owner-a").is_ok(), "slot freed on drop");
        harness.finish().await;
    }

    #[tokio::test]
    async fn transfer_share_is_per_owner_across_projects() {
        let _serial = LANE_SERIAL.lock().await;
        let (harness, _app, _production, _preview) = harness_with_targets().await;
        // Four projects owned by the same test user: the owner's two slots
        // cover them all, and further takes shed no matter which project
        // they name. (The lane key is `app.user_id`, never the project id.)
        let mut owners = Vec::new();
        for (i, slug) in ["w1", "w2", "w3", "w4"].iter().enumerate() {
            let seeded = seed_app(&harness.state.pool, slug, 32100 + i as i64).await;
            owners.push(seeded.user_id.clone());
        }
        assert!(
            owners.iter().all(|user| user == "local"),
            "one shared owner"
        );
        let held = vec![
            take_transfer_slot(&owners[0]).expect("slot"),
            take_transfer_slot(&owners[1]).expect("slot"),
        ];
        assert!(
            take_transfer_slot(&owners[2]).is_err(),
            "owner share caps four projects"
        );
        assert!(
            take_transfer_slot(&owners[3]).is_err(),
            "owner share caps four projects"
        );
        drop(held);
        harness.finish().await;
    }

    #[tokio::test]
    async fn uploads_key_the_owner_share_through_the_handler() {
        let _serial = LANE_SERIAL.lock().await;
        let (harness, app, _production, _preview) = harness_with_targets().await;
        // Four projects, one owner: with the owner's share held, every
        // upload through `r2_upload` sheds before any backend is touched
        // (no cello in tests). A project-id key would not shed here.
        let mut apps = vec![app];
        for (i, slug) in ["u2", "u3", "u4"].iter().enumerate() {
            apps.push(seed_app(&harness.state.pool, slug, 32200 + i as i64).await);
        }
        assert!(
            apps.iter().all(|a| a.user_id == "local"),
            "one shared owner"
        );
        let mut held = Vec::new();
        for _ in 0..TRANSFER_PER_OWNER {
            held.push(take_transfer_slot("local").expect("share slot"));
        }
        for (i, app) in apps.iter().enumerate() {
            let access = grant_access(
                &harness.state.pool,
                &[Scope::ProjectDataWrite],
                authority::Resource::Project {
                    project_id: app.id.clone(),
                },
            )
            .await;
            let res = r2_upload(
                &harness.state,
                &access,
                &app.id,
                None,
                "files",
                "k.bin",
                None,
                Body::from(vec![b'x'; 8]),
            )
            .await;
            assert_eq!(
                res.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "upload {i} sheds on the owner share"
            );
        }
        drop(held);
        harness.finish().await;
    }

    #[tokio::test]
    async fn dropped_body_frees_slot_without_kill() {
        let _serial = LANE_SERIAL.lock().await;
        // A backend child that would sleep out the whole test, behind a
        // body that is dropped without ever being polled: the slot frees
        // at once, and the later watchdog finds `None` and never kills.
        let mut child = tokio::process::Command::new("sleep");
        child.arg("30").kill_on_drop(true);
        {
            use std::os::unix::process::CommandExt as _;
            child.as_std_mut().process_group(0);
        }
        let mut child = child.spawn().expect("spawn sleeper");
        let pid = child.id().expect("child pid");
        let waiter = tokio::spawn(async move { child.wait().await });
        let guard = take_transfer_slot("owner-drop").expect("slot");
        let shared = Arc::new(std::sync::Mutex::new(Some(guard)));
        let inner = futures::stream::pending::<Result<bytes::Bytes, std::io::Error>>().boxed();
        let body = download_body_stream(shared.clone(), inner);
        drop(body);
        assert!(
            take_transfer_slot("owner-drop").is_ok(),
            "slot freed on drop"
        );
        spawn_transfer_watchdog(shared, Some(pid), Duration::from_millis(100))
            .await
            .expect("watchdog fired");
        // The watchdog ran and found `None`: the sleeper must be alive.
        assert_eq!(
            unsafe { libc::kill(pid as i32, 0) },
            0,
            "no killpg after the drop"
        );
        crate::host::exec::kill_group(pid);
        let status = waiter.await.expect("joined").expect("wait");
        assert!(!status.success(), "cleanup killed the sleeper");
    }

    #[tokio::test]
    async fn watchdog_frees_slot_and_kills_child_without_polling() {
        let _serial = LANE_SERIAL.lock().await;
        // A backend child that would sleep out the whole test: nothing ever
        // polls it, mirroring a client that stops reading mid-download.
        let mut child = tokio::process::Command::new("sleep");
        child.arg("30").kill_on_drop(true);
        {
            use std::os::unix::process::CommandExt as _;
            child.as_std_mut().process_group(0);
        }
        let mut child = child.spawn().expect("spawn sleeper");
        let pid = child.id().expect("child pid");
        let waiter = tokio::spawn(async move { child.wait().await });
        let guard = take_transfer_slot("owner-wd").expect("slot");
        let shared = Arc::new(std::sync::Mutex::new(Some(guard)));
        spawn_transfer_watchdog(shared.clone(), Some(pid), Duration::from_millis(100));
        // The stream is never polled; still, after the deadline the child
        // is dead (reaped here) and the slot is free again.
        let status = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("reaped after kill")
            .expect("waiter joined")
            .expect("wait");
        assert!(!status.success(), "watchdog killed the sleeper");
        assert!(
            take_transfer_slot("owner-wd").is_ok(),
            "slot freed by watchdog"
        );
    }

    #[tokio::test]
    async fn trickled_upload_fails_and_removes_the_spool() {
        let _serial = LANE_SERIAL.lock().await;
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // A body that never yields: the spool deadline cuts it, the audit
        // lands `failed`, and the partial spool is removed.
        let guard = take_transfer_slot("owner-trickle").expect("slot");
        let hanging = Body::from_stream(futures::stream::pending::<
            Result<bytes::Bytes, std::io::Error>,
        >());
        let res = upload_inner(
            &harness.state,
            &access,
            app.clone(),
            None,
            None,
            "files".to_string(),
            "trickle.bin".to_string(),
            None,
            hanging,
            Duration::from_millis(200),
            guard,
        )
        .await;
        assert_eq!(res.status(), StatusCode::REQUEST_TIMEOUT);
        let outcomes: Vec<String> = sqlx::query_scalar(
            "SELECT outcome FROM audit_log WHERE action = 'data.r2.put' ORDER BY rowid",
        )
        .fetch_all(&harness.state.pool)
        .await
        .expect("audit rows");
        assert_eq!(
            outcomes,
            vec!["attempted".to_string(), "failed".to_string()]
        );
        let dir = exec::work_root(&harness.state.config).join("r2-upload");
        let leftovers = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(leftovers, 0, "partial spool removed");
        harness.finish().await;
    }

    #[tokio::test]
    async fn padded_keys_are_rejected_not_trimmed() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // Leading/trailing whitespace is a 400 here, never a silent
        // normalization onto another key — and no backend is touched.
        for key in [" a", "a ", " a "] {
            let denied = r2_delete(&harness.state, &access, &app.id, None, "files", key).await;
            assert!(matches!(denied, Err(ApiError::BadRequest(_))), "{key:?}");
        }
        harness.finish().await;
    }
}
