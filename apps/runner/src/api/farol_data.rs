//! Typed project-data routes (Farol stack spec §§4.2–4.3, §10).
//!
//! The dashboard parity list needs D1 browsing/editing, read-only Durable
//! Object inspection, and R2 browsing/upload/delete directly against the
//! runner: `GET/POST /api/v1/projects/{project_id}/data/...`, plus the MCP tool
//! `d1_query`. The REST handlers below are thin adapters over the shared
//! callbacks, so HTTP and MCP cannot disagree.
//!
//! Authorization (stack spec §4.2):
//!
//! - Reads need `project:data:read`; every mutation — curated D1 writes,
//!   every raw `d1/query` statement (Cello has no per-statement engine
//!   time limit, so there is no read-only raw path), R2 put/delete — needs
//!   the corresponding `project:data:write` scope.
//! - Scope is verified before any existence lookup: a grant that cannot
//!   touch the address gets 403 whether or not the rows exist, so denials
//!   are never a project oracle. A missing row (or a row owned by another
//!   project) reads as 404.
//! - Every route takes an optional `?target=` naming a `deployment_target`
//!   row of the project (absent = the production default). Each target
//!   addresses its own isolated storage (stack spec §4.2): production serves
//!   the production fleet's bucket, a preview row serves its environment's
//!   own `envs/<slug>/<label>` bucket. A target-scoped grant may address
//!   only its own target; a project- or instance-scoped data grant may
//!   address any target of the project.
//!   Cross-project rows read as 404, never as data from another project.
//! - The backing store is the addressed target's deployed storage (the same
//!   services the `/v1` storage routes use — never `/v1` itself).
//!
//! Caps: row pages clamp to `1..=100`, raw `SELECT`/`VALUES` run wrapped so
//! the engine stops after the page plus one (anything else runs as-is),
//! raw queries add a 100-row plus 256 KiB byte budget (`truncated` set when
//! any cap cuts the tail), R2 listings to `1..=100`, DO probes to 200
//! instances with bounded concurrency, R2 uploads stream to a spool file
//! under the configurable `RUNNER_FAROL_R2_UPLOAD_CAP` (100 MiB default)
//! and are refused with 413 past it, downloads stream the bytes (never
//! buffered whole) up to the larger of the 64 MiB default and the upload
//! cap. Address segments with surrounding whitespace are rejected, never
//! trimmed. Backend failures are scrubbed to `data store unavailable` at
//! this module's edge.
//!
//! Concurrency lanes: at most 8 concurrent R2 transfers (uploads plus
//! streaming downloads) and 16 concurrent data mutations, each with a
//! per-owner share (2 transfers, 4 mutations, keyed on the app's `user_id`)
//! so one account cannot fill the global lane however many projects it
//! spreads the load over; past either the route sheds with 503
//! `transfer_busy` / `mutation_busy` plus `Retry-After: 5`. Uploads take
//! only the transfer lane. Two independent deadlines bound a download: a
//! stalled backend errors the body stream after 60 s without a chunk
//! (killing the child and freeing the slot), and a watchdog frees the slot
//! and kills the backend child a grace plus the size at 256 KiB/s after the
//! response starts even if the client never reads again. A stalled upload
//! body is cut after 120 s with a `failed` audit row and the partial spool
//! removed. There is no `Idempotency-Key` deduplication:
//! a retried POST/PUT/DELETE after a 503 replays the whole backend call,
//! so `data.d1.write` callers must make their own retries idempotent
//! (curated writes keyed on stable row keys, raw SQL guarded by
//! preconditions).
//!
//! Every mutation runs with its audit lifecycle: `attempted` is recorded
//! before the backend runs, `ok` / `failed` after — in a spawned task that
//! always completes, even if the client-wait budget drops the handler
//! mid-flight (even a panicking backend still lands `failed`) — and every
//! gate refusal writes `denied`. Who, what, where, and a fixed-word outcome
//! only: never secret values or application data, and a failed append never
//! fails the operation itself. Denials for addresses outside the grant's
//! own project (or with malformed ids) are not audited at all: writing
//! them would let anyone mint rows against arbitrary project ids.

use axum::{
    body::Body,
    extract::{Extension, Path, Query, Request, State},
    http::{header, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::{FutureExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::db;
use crate::deployment_target;
use crate::host::storage as host_storage;
use crate::host::{exec, storage::r2 as r2_host};
use crate::models::{App, Environment};
use crate::service::data as svc;
use crate::AppState;

/// Concurrent R2 transfers (uploads plus streaming downloads) before 503.
/// The download holds its slot inside the body stream, so the lane bound
/// covers the slow send — not just the handler.
pub(crate) const TRANSFER_CONCURRENCY: usize = 8;
static TRANSFER_LANE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(TRANSFER_CONCURRENCY);
/// One owner's share of the transfer lane: no single account can fill the
/// global lane with stalled downloads or trickled uploads, however many
/// projects it spreads them over.
pub(crate) const TRANSFER_PER_OWNER: usize = 2;
/// Concurrent data mutations (D1 writes, raw queries, R2 deletes) before
/// 503. Uploads take only the transfer lane, never this one.
pub(crate) const MUTATION_CONCURRENCY: usize = 16;
static MUTATION_LANE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MUTATION_CONCURRENCY);
/// One owner's share of the mutation lane.
pub(crate) const MUTATION_PER_OWNER: usize = 4;

/// Per-owner in-use counts, enforcing the share of each lane. A plain
/// mutex is enough: the critical sections never await.
static TRANSFER_COUNTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
static MUTATION_COUNTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn lane_counts(
    global: &'static std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, usize>>,
    >,
) -> &'static std::sync::Mutex<std::collections::HashMap<String, usize>> {
    global
}

/// A held lane slot: the global semaphore permit plus this project's share
/// count, released together on drop — so an errored, timed-out, or dropped
/// transfer always frees both.
pub(crate) struct LaneGuard {
    owner: String,
    transfer: bool,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

impl Drop for LaneGuard {
    fn drop(&mut self) {
        let counts = lane_counts(if self.transfer {
            &TRANSFER_COUNTS
        } else {
            &MUTATION_COUNTS
        });
        let mut counts = counts.lock().expect("lane counts");
        if let Some(n) = counts.get_mut(&self.owner) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.remove(&self.owner);
            }
        }
    }
}

/// Take a transfer slot for `owner` (the app's `user_id`): the per-owner
/// share first, then the global lane. Sheds with 503 `transfer_busy` when
/// either is full — the share keeps one account's stalled bodies, spread
/// over any number of projects, from blocking the rest.
fn take_transfer_slot(owner: &str) -> Result<LaneGuard, ApiError> {
    take_lane_slot(
        owner,
        true,
        TRANSFER_PER_OWNER,
        &TRANSFER_LANE,
        &TRANSFER_COUNTS,
        "transfer_busy",
        "R2 transfer concurrency exhausted; retry shortly",
    )
}

/// Take a mutation slot for `owner`, shedding with 503 `mutation_busy`.
fn take_mutation_slot(owner: &str) -> Result<LaneGuard, ApiError> {
    take_lane_slot(
        owner,
        false,
        MUTATION_PER_OWNER,
        &MUTATION_LANE,
        &MUTATION_COUNTS,
        "mutation_busy",
        "data mutation concurrency exhausted; retry shortly",
    )
}

#[allow(clippy::too_many_arguments)]
fn take_lane_slot(
    owner: &str,
    transfer: bool,
    share: usize,
    lane: &'static tokio::sync::Semaphore,
    counts: &'static std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, usize>>,
    >,
    code: &'static str,
    message: &'static str,
) -> Result<LaneGuard, ApiError> {
    {
        let mut counts = lane_counts(counts).lock().expect("lane counts");
        let n = counts.get(owner).copied().unwrap_or(0);
        if n >= share {
            return Err(ApiError::busy(code, message));
        }
        counts.insert(owner.to_string(), n + 1);
    }
    match lane.try_acquire() {
        Ok(permit) => Ok(LaneGuard {
            owner: owner.to_string(),
            transfer,
            _permit: permit,
        }),
        Err(_) => {
            let mut counts = lane_counts(counts).lock().expect("lane counts");
            if let Some(n) = counts.get_mut(owner) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    counts.remove(owner);
                }
            }
            Err(ApiError::busy(code, message))
        }
    }
}

/// Grace before the transfer watchdog fires, on top of the size-derived
/// allowance: long enough for honest slow starts, short of forever.
pub(crate) const WATCHDOG_BASE: Duration = Duration::from_secs(60);
/// Minimum sustained download rate the watchdog enforces: a client slower
/// than this on average loses its slot (and its backend child) instead of
/// holding the lane open.
pub(crate) const WATCHDOG_MIN_RATE: u64 = 256 * 1024;

/// Absolute watchdog deadline for an object of `size` bytes: the grace
/// plus the size at the minimum rate. Pure so the pacing stays
/// unit-testable.
pub(crate) fn watchdog_deadline(size: u64) -> Duration {
    WATCHDOG_BASE + Duration::from_secs(size / WATCHDOG_MIN_RATE.max(1))
}

/// Watch a download independently of body polling: after `deadline`, take
/// the guard out of `shared` (freeing the slot even if the client never
/// reads again) and kill the backend child's process group so blocked
/// children cannot pile up across reconnects. A finished stream finds
/// `None` and the task ends silently. Dropping the handle detaches the
/// task; the guard inside still fires.
pub(crate) fn spawn_transfer_watchdog(
    shared: Arc<std::sync::Mutex<Option<LaneGuard>>>,
    pid: Option<u32>,
    deadline: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(deadline).await;
        let taken = shared.lock().map(|mut slot| slot.take()).unwrap_or(None);
        if taken.is_some() {
            // Slot freed by the drop above; kill the backend so a stalled
            // client cannot park a blocked child behind every reconnect.
            if let Some(pid) = pid {
                crate::host::exec::kill_group(pid);
            }
        }
    })
}

/// The download body's share of the transfer guard: dropping the stream —
/// client disconnect, cancel, or end — takes the guard out of the shared
/// slot at once, so the slot frees immediately and a later watchdog finds
/// `None` and never kills. Moving the state between polls does not drop.
pub(crate) struct SlotFreeOnDrop {
    shared: Arc<std::sync::Mutex<Option<LaneGuard>>>,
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
    shared: Arc<std::sync::Mutex<Option<LaneGuard>>>,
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

/// `?target=` (alias `?target_id=`): the addressed `deployment_target` row.
/// Absent is the production default; a given id must belong to the project,
/// else 404. Never across projects.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct TargetQuery {
    #[serde(default, alias = "target_id")]
    pub target: Option<String>,
}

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

/// `POST .../data/d1/{database}/query` body: one SQL statement. Raw queries
/// always need `project:data:write` (there is no per-statement engine time
/// limit, so no read-only path) and are audited.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1QueryBody {
    pub sql: String,
    #[serde(default)]
    pub max_rows: Option<u64>,
}

/// `POST .../data/r2/{bucket}/delete` body: up to 100 keys in one call.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2DeleteManyBody {
    pub keys: Vec<String>,
}

/// D1 database names bound in the deployed config.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1Databases {
    pub databases: Vec<String>,
}

/// R2 bucket names bound in the deployed config.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct R2Buckets {
    pub buckets: Vec<String>,
}

/// Durable Object class names bound in the deployed config.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DoClasses {
    pub classes: Vec<String>,
}

/// Read-only DO inspection for one class: instance ids plus each handler's
/// own `?read=1` preview. Capped before probing — see
/// [`host_storage::durable::DO_PROBE_CAP`].
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DoInspect {
    pub class_name: String,
    pub instances: Vec<host_storage::durable::DoInstance>,
    pub truncated: bool,
}

/// One curated D1 write or R2 delete-many outcome.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MutationResult {
    pub ok: bool,
    pub deleted: u64,
}

/// One R2 upload outcome.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UploadResult {
    pub ok: bool,
    pub key: String,
    pub bytes: u64,
}

/// Default R2 listing page.
const R2_LIST_DEFAULT: u32 = 50;
/// Hard cap: one R2 listing page never carries more than this many objects.
const R2_LIST_MAX: u32 = 100;
/// Default raw-query page.
const RAW_QUERY_DEFAULT_ROWS: u64 = 50;
/// Largest raw SQL text the query endpoint accepts.
const MAX_SQL_CHARS: usize = 16_384;
/// Largest SQL text the unwrapped Void `d1/query` proxy accepts: the stock
/// CLI sends `--file` contents inline up to its 100 KiB import threshold,
/// and the proxy must run them as-is. The row/byte caps still bound the page.
pub(crate) const VOID_QUERY_MAX_SQL: usize = 100_000;
/// Largest SQL text the whole-file exec path accepts: migration files are
/// capped at 1 MiB at the route edge, and the SQL rides a file (never the
/// argv) so the whole file runs as-is.
pub(crate) const D1_EXEC_MAX_SQL: usize = 1024 * 1024;
/// Client-wait budget for D1 mutations: above Cello's own 30 s subprocess
/// cap, so a slow write answers instead of 504ing while it still commits.
pub(crate) const D1_MUTATION_BUDGET: Duration = Duration::from_secs(45);
/// Client-wait budget for one R2 multi-delete call.
pub(crate) const R2_DELETE_BUDGET: Duration = Duration::from_secs(120);
/// Client-wait budget for the default-capped streaming upload: a minute of
/// headroom plus 1 s per MiB of the 100 MiB default cap (160 s). Computed
/// from the default cap because the edge policy has no config: raising
/// `RUNNER_FAROL_R2_UPLOAD_CAP` past this budget 504s the client while the
/// spawned task still completes and audits.
pub(crate) const UPLOAD_BUDGET: Duration = Duration::from_secs(60 + 100);
/// Client-wait budget for a default-capped object download: a minute plus
/// 1 s per MiB of the 64 MiB default download cap (124 s). Same caveat as
/// [`UPLOAD_BUDGET`] when the cap is raised.
pub(crate) const DOWNLOAD_BUDGET: Duration = Duration::from_secs(60 + 64);

/// The `{code, message}` shape every data-route denial renders: the edge
/// policy passes JSON error bodies through untouched, so the 403 code below
/// survives to the dashboard (unlike the generic status-mapped codes).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DataError {
    pub code: String,
    pub message: String,
}

/// Client-wait budget for one request: the 15 s edge default, except the
/// routes whose backends legitimately run longer. Slow uploads, downloads,
/// and mutations must not be cut at 15 s while their backend still runs.
/// Pure so the mapping stays unit-testable.
pub(crate) fn route_budget(method: &Method, path: &str) -> Duration {
    const DEFAULT: Duration = Duration::from_secs(15);
    let Some(rest) = path
        .strip_prefix("/api/v1/projects/")
        .or_else(|| path.strip_prefix("/v1/projects/"))
    else {
        return DEFAULT;
    };
    // `{project}/data/...`: path params never carry a raw `/`, so the
    // suffix match below cannot be confused by a bucket or table name.
    let Some((_, data)) = rest.split_once("/data/") else {
        return DEFAULT;
    };
    if *method == Method::PUT && data.starts_with("r2/") && data.ends_with("/object") {
        return UPLOAD_BUDGET;
    }
    if *method == Method::GET && data.starts_with("r2/") && data.ends_with("/object/raw") {
        return DOWNLOAD_BUDGET;
    }
    if *method == Method::POST
        && data.starts_with("d1/")
        && (data.ends_with("/write") || data.ends_with("/delete-rows") || data.ends_with("/query"))
    {
        return D1_MUTATION_BUDGET;
    }
    if (*method == Method::DELETE && data.starts_with("r2/") && data.ends_with("/object"))
        || (*method == Method::POST && data.starts_with("r2/") && data.ends_with("/delete"))
    {
        return R2_DELETE_BUDGET;
    }
    if data.starts_with("kv/") {
        return KV_BUDGET;
    }
    DEFAULT
}

/// Client-wait budget for KV routes: a `cello kv` call may find the fleet and
/// reach the namespace cell before answering.
pub(crate) const KV_BUDGET: Duration = Duration::from_secs(30);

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

/// An address segment (database, table, class, bucket, key, prefix, project,
/// target) with no surrounding whitespace: padding is rejected, never
/// silently trimmed, so `" a"` cannot act on `"a"`.
pub(crate) fn segment<'a>(value: &'a str, what: &'static str) -> Result<&'a str, ApiError> {
    if value.is_empty() || value != value.trim() {
        return Err(ApiError::bad(format!("invalid {what}")));
    }
    Ok(value)
}

/// Scrub backend internals at the module boundary: datastore failures carry
/// argv, buckets, and stderr, which must never reach the client. The chain
/// is logged here; the body stays generic. Non-internal errors (bad input,
/// missing rows, denials) already carry safe messages and pass through.
pub(crate) fn scrub_error(error: ApiError) -> ApiError {
    match error {
        ApiError::Internal(message) => {
            tracing::warn!(
                message,
                "project data: backend failure (scrubbed from client)"
            );
            ApiError::internal_fixed("data store unavailable")
        }
        other => other,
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

/// Route table for this module. The parent merges it into the combined
/// `/api/v1` router under the scoped-grant middleware, which places [`Access`]
/// in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route(
            "/projects/{project_id}/data/d1",
            get(list_databases_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/tables",
            get(list_tables_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/tables/{table}/schema",
            get(table_schema_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/tables/{table}/rows",
            post(table_rows_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/write",
            post(d1_write_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/delete-rows",
            post(d1_delete_rows_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/d1/{database}/query",
            post(d1_query_handler),
        )
        .farol_route("/projects/{project_id}/data/do", get(list_classes_handler))
        .farol_route(
            "/projects/{project_id}/data/do/{class}",
            get(inspect_class_handler),
        )
        .farol_route("/projects/{project_id}/data/r2", get(list_buckets_handler))
        .farol_route(
            "/projects/{project_id}/data/r2/{bucket}",
            get(list_objects_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/r2/{bucket}/object",
            get(get_object_handler)
                .put(upload_handler)
                .delete(delete_object_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/r2/{bucket}/object/raw",
            get(download_handler),
        )
        .farol_route(
            "/projects/{project_id}/data/r2/{bucket}/delete",
            post(delete_many_handler),
        )
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
/// The parent merges it into the combined OpenAPI document and supplies the
/// shared security scheme and error responses.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_databases_handler,
        list_tables_handler,
        table_schema_handler,
        table_rows_handler,
        d1_write_handler,
        d1_delete_rows_handler,
        d1_query_handler,
        list_classes_handler,
        inspect_class_handler,
        list_buckets_handler,
        list_objects_handler,
        get_object_handler,
        download_handler,
        upload_handler,
        delete_object_handler,
        delete_many_handler
    ),
    components(schemas(
        DataError,
        R2Buckets,
        DoClasses,
        DoInspect,
        MutationResult,
        UploadResult,
        D1QueryBody,
        R2DeleteManyBody,
        host_storage::d1::D1Tables,
        host_storage::d1::D1TableInfo,
        host_storage::d1::D1TableSchemaRaw,
        host_storage::d1::D1Column,
        host_storage::d1::D1ForeignKey,
        host_storage::d1::D1Index,
        host_storage::d1::D1Rows,
        host_storage::d1::D1RowsBody,
        host_storage::d1::D1Filter,
        host_storage::d1::D1FilterOp,
        host_storage::d1::D1Sort,
        host_storage::d1::D1WriteBody,
        host_storage::d1::D1WriteOp,
        host_storage::d1::D1DeleteRowsBody,
        host_storage::d1::RawQueryResult,
        host_storage::durable::DoInstance,
        host_storage::r2::R2Preview,
        host_storage::r2::R2Folder,
        host_storage::r2::R2Object,
        host_storage::r2::R2File
    ))
)]
pub(super) struct DataApi;

/// The addressed data scope: the project row plus the pinned target (None =
/// the production default), plus the preview environment row when a preview
/// target is addressed (None = production). Every handler resolves this
/// first — scope (403) before existence (404) — then addresses that
/// target's own storage (stack spec §4.2: preview grants never touch
/// production bytes, and production grants addressing a preview never
/// touch production bytes either).
pub(crate) struct ResolvedScope {
    pub(crate) app: App,
    pub(crate) target_id: Option<String>,
    pub(crate) env: Option<Environment>,
}

/// Whether one raw SQL text is a single runnable statement: nonempty,
/// within the char cap, with no statement separator. There is no read-only
/// path — Cello has no per-statement engine time limit, so every raw query
/// needs `project:data:write`. Pure, so the validation stays unit-testable
/// without a store.
fn validate_sql(sql: &str) -> Result<(), ApiError> {
    if sql.len() > MAX_SQL_CHARS {
        return Err(ApiError::bad("sql exceeds the 16 KiB cap"));
    }
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad("empty sql"));
    }
    if trimmed.contains(';') {
        return Err(ApiError::bad("single statement only"));
    }
    Ok(())
}
/// [`validate_sql`] without the single-statement rule and with a
/// caller-chosen SQL cap: the unwrapped Void proxy accepts the CLI's
/// `--file` import threshold, the whole-file exec path the migration file
/// cap. Pure, like the strict version.
fn validate_sql_capped(sql: &str, max_sql: usize) -> Result<(), ApiError> {
    if sql.len() > max_sql {
        return Err(ApiError::bad(format!(
            "sql exceeds the {} cap",
            humansize(max_sql)
        )));
    }
    if sql.trim().is_empty() {
        return Err(ApiError::bad("empty sql"));
    }
    Ok(())
}
/// Short byte-cap label for SQL refusals (`16384` reads as `16 KiB`).
fn humansize(bytes: usize) -> String {
    if bytes.is_multiple_of(1024) {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{bytes} bytes")
    }
}

/// Resolve the project row and pin the addressed target, gating on `scope`
/// first: 403 before any existence lookup, so a grant that cannot touch the
/// address learns nothing about which rows exist. A target id that is
/// missing or owned by another project reads as 404. A preview target
/// pins its environment row too, so the call addresses the preview's own
/// storage (stack spec §4.2); a preview target with no deployed environment
/// yet reads as 404. Every denial writes its `denied` audit row
/// (best-effort, never masking the denial): denials name the attempted
/// `action`, never secrets or app data.
pub(crate) async fn resolve_scope(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    scope: Scope,
    action: &'static str,
) -> Result<ResolvedScope, ApiError> {
    let project = segment(project, "project")?;
    let target = match target {
        None => None,
        Some(t) if t.trim().is_empty() => None,
        Some(t) => Some(segment(t, "target")?),
    };
    // Resolve an id or a slug before the scope check (the canonical row id
    // is what a project grant names); an unknown address is checked against
    // the raw input so an unauthorized caller still reads 403, never a 404
    // project oracle.
    let app = match crate::service::projects::resolve_project(&state.pool, project).await {
        Ok(app) => Some(app),
        Err(ApiError::NotFound(_)) => None,
        Err(error) => return Err(scrub_error(error)),
    };
    let canonical = app.as_ref().map(|app| app.id.as_str()).unwrap_or(project);
    if !access.allows(scope, Some(canonical), target) {
        audit_denied(state, access, action, canonical, target).await;
        return Err(ApiError::forbidden("grant does not allow this data scope"));
    }
    let Some(app) = app else {
        return Err(ApiError::not_found("project not found"));
    };
    // The target check runs after the scope gate and the project lookup,
    // so denials stay ordered 403 before 404.
    let Some(id) = target else {
        return Ok(ResolvedScope {
            app,
            target_id: None,
            env: None,
        });
    };
    let row = match deployment_target::get_target(&state.pool, id).await {
        Ok(Some(row)) if row.app_id == app.id => row,
        Ok(_) => return Err(ApiError::not_found("target not found")),
        Err(e) => return Err(datastore(e)),
    };
    if row.kind != deployment_target::TargetKind::Preview {
        return Ok(ResolvedScope {
            app,
            target_id: Some(row.id),
            env: None,
        });
    }
    let env = match db::get_environment_by_ref(&state.pool, &app.id, &row.source_ref).await {
        Ok(Some(env)) => env,
        Ok(None) => return Err(ApiError::not_found("preview storage not deployed")),
        Err(e) => return Err(datastore(e)),
    };
    Ok(ResolvedScope {
        app,
        target_id: Some(row.id),
        env: Some(env),
    })
}

/// Datastore failure mapped for the client: the chain stays in the runner
/// log, the body stays a generic 500.
fn datastore(e: sqlx::Error) -> ApiError {
    tracing::warn!(error = %e, "project data: datastore read failed");
    ApiError::internal("data store unavailable")
}

/// Best-effort data audit: a failure to append never fails the operation
/// itself, it only logs. Carries who, what, where, and a fixed-word outcome
/// — never secret values or app data. Outcomes are `attempted` (before the
/// backend runs), `ok` / `failed` (after), and `denied` (the gate refused).
async fn audit_data(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &'static str,
    project_id: &str,
    target_id: Option<&str>,
    outcome: &'static str,
) {
    let entry = authority::audit::AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id: Some(project_id.to_string()),
        target_id: target_id.map(str::to_string),
        sha: None,
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = authority::audit::write_audit(pool, &entry).await {
        tracing::warn!(%e, action, "project data audit write failed");
    }
}

/// Whether an id may appear in an audit row: ids are segment-checked
/// (nonempty, unpadded) but still attacker-controlled (`"!!!"`, a spread of
/// whitespace-trimmed padding), so only identifier-shaped values audit, and
/// only against the grant's own project. Covers real [`Access`] ids (UUIDs)
/// with room to spare.
pub(crate) fn auditable_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The gate's `denied` row, written only when it names the grant's own
/// project with a well-formed id: a project-scoped grant denied on its own
/// project audits; an instance grant audits any well-formed id; anything
/// cross-project or malformed is refused silently, so denials cannot mint
/// audit rows against arbitrary projects.
async fn audit_denied(
    state: &AppState,
    access: &Access,
    action: &'static str,
    project: &str,
    target: Option<&str>,
) {
    if !auditable_id(project) {
        return;
    }
    if target.is_some_and(|t| !auditable_id(t)) {
        return;
    }
    let own = match &access.resource {
        authority::Resource::Instance => true,
        authority::Resource::Project { project_id } => project_id == project,
        authority::Resource::Target { project_id, .. } => project_id == project,
    };
    if !own {
        return;
    }
    audit_data(&state.pool, access, action, project, target, "denied").await;
}

/// Run a mutation plus its audit in a spawned task that always completes:
/// `attempted` is recorded inside the task before the backend runs, `ok` /
/// `failed` after — even if the handler is dropped (edge timeout)
/// mid-flight, the task runs on and the audit row still lands; even a
/// panicking backend lands `failed` via the unwind guard. The lane sheds
/// with 503 `mutation_busy` past [`MUTATION_CONCURRENCY`]. Returns the
/// backend outcome to the handler, scrubbed of internals at the caller's
/// edge.
pub(crate) async fn run_mutation<T, F, Fut, E>(
    state: &AppState,
    access: &Access,
    action: &'static str,
    project: &str,
    owner: &str,
    target_id: Option<&str>,
    op: F,
) -> Result<T, E>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, E>> + Send,
    E: From<ApiError> + Send + 'static,
{
    let guard = take_mutation_slot(owner).map_err(E::from)?;
    let pool = state.pool.clone();
    let access = access.clone();
    let project = project.to_string();
    let target_id = target_id.map(str::to_string);
    let task = tokio::spawn(async move {
        let _guard = guard;
        audit_data(
            &pool,
            &access,
            action,
            &project,
            target_id.as_deref(),
            "attempted",
        )
        .await;
        let outcome = AssertUnwindSafe(op())
            .catch_unwind()
            .await
            .map_err(|_| E::from(ApiError::internal("data mutation task failed")))
            .and_then(|inner| inner);
        let word = if outcome.is_ok() { "ok" } else { "failed" };
        audit_data(&pool, &access, action, &project, target_id.as_deref(), word).await;
        outcome
    });
    match task.await {
        Ok(outcome) => outcome,
        Err(_) => Err(E::from(ApiError::internal("data mutation task failed"))),
    }
}

/// Re-check the addressed environment inside a mutation task, after any
/// spool and right before the backend runs: a teardown that landed after
/// `resolve_scope` must refuse instead of writing into a wiped prefix (or a
/// recreated cell) that the next environment to reuse the label inherits.
/// Fails closed on row absence, app mismatch, or the in-memory teardown
/// mark. Production (no environment) always passes.
/// D1 database names bound in the project's deployed config. Needs
/// `project:data:read` on the addressed target.
pub async fn list_databases(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<D1Databases, ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.d1.read",
    )
    .await?;
    let mut databases = svc::list(state, &resolved.app.id, resolved.env.as_ref())
        .await
        .map_err(scrub_error)?
        .into_iter()
        .filter(|item| item.kind == "d1")
        .map(|item| item.name)
        .collect::<Vec<_>>();
    databases.sort();
    Ok(D1Databases { databases })
}

/// One D1 table listing. Needs `project:data:read` on the addressed target.
pub async fn d1_tables(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
) -> Result<host_storage::d1::D1Tables, ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.d1.read",
    )
    .await?;
    let database = segment(database, "database")?;
    svc::d1::d1_tables(state, &resolved.app.id, resolved.env.as_ref(), database)
        .await
        .map_err(scrub_error)
}

/// One D1 table schema. Needs `project:data:read` on the addressed target.
pub async fn d1_schema(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    table: &str,
) -> Result<host_storage::d1::D1TableSchemaRaw, ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.d1.read",
    )
    .await?;
    let database = segment(database, "database")?;
    let table = segment(table, "table")?;
    svc::d1::d1_schema(
        state,
        &resolved.app.id,
        resolved.env.as_ref(),
        database,
        table,
    )
    .await
    .map_err(scrub_error)
}

/// One page of D1 rows (clamped to `1..=100` rows). Needs `project:data:read`.
pub async fn d1_rows(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    table: &str,
    body: host_storage::d1::D1RowsBody,
) -> Result<host_storage::d1::D1Rows, ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.d1.read",
    )
    .await?;
    let database = segment(database, "database")?;
    let table = segment(table, "table")?;
    let query = host_storage::d1::D1RowsQuery {
        table: table.to_string(),
        page: body.page,
        page_size: body.page_size.clamp(1, 100),
        sort: body.sort,
        filters: body.filters,
        search: body.search,
    };
    svc::d1::d1_rows(
        state,
        &resolved.app.id,
        resolved.env.as_ref(),
        database,
        &query,
    )
    .await
    .map_err(scrub_error)
}

/// One curated D1 write (insert/update/delete). Needs `project:data:write`;
/// the `attempted`/`ok`/`failed` audit lifecycle always completes, even if
/// the handler is dropped mid-flight.
pub async fn d1_write_op(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    body: host_storage::d1::D1WriteBody,
) -> Result<MutationResult, ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.d1.write",
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let database = segment(database, "database")?.to_string();
    let table = segment(&body.table, "table")?.to_string();
    let op = body.op.as_str().to_string();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    run_mutation(
        state,
        access,
        "data.d1.write",
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            svc::d1::d1_write(
                &task_state,
                &task_app.id,
                task_env.as_ref(),
                &database,
                &op,
                &table,
                &body.values,
                &body.key,
            )
            .await
            .map_err(scrub_error)?;
            Ok(MutationResult {
                ok: true,
                deleted: 0,
            })
        },
    )
    .await
}

/// Delete 1..=100 D1 rows by key. Needs `project:data:write`; the
/// `attempted`/`ok`/`failed` audit lifecycle always completes, even if the
/// handler is dropped mid-flight.
pub async fn d1_delete_rows(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    body: host_storage::d1::D1DeleteRowsBody,
) -> Result<MutationResult, ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.d1.delete_rows",
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let database = segment(database, "database")?.to_string();
    let table = segment(&body.table, "table")?.to_string();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    run_mutation(
        state,
        access,
        "data.d1.delete_rows",
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let deleted = svc::d1::d1_delete_rows(
                &task_state,
                &task_app.id,
                task_env.as_ref(),
                &database,
                &table,
                &body.keys,
            )
            .await
            .map_err(scrub_error)?;
            Ok(MutationResult { ok: true, deleted })
        },
    )
    .await
}

/// Run one SQL statement. Always needs `project:data:write`: Cello has no
/// per-statement engine time limit, so there is no read-only path (a
/// recursive CTE behind `SELECT` would run unbounded on a read grant).
/// Single statement, row- and byte-capped, with the `attempted`/`ok`/`failed`
/// audit lifecycle. Shared by REST and MCP.
pub async fn d1_query(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    database: &str,
    sql: &str,
    max_rows: Option<u64>,
) -> Result<host_storage::d1::RawQueryResult, ApiError> {
    validate_sql(sql)?;
    d1_raw(
        state,
        access,
        D1Access {
            project,
            target,
            scope: Scope::ProjectDataWrite,
            action: "data.d1.query",
        },
        database,
        sql,
        max_rows,
    )
    .await
}

/// One D1 call's gate: the project (and optional preview target) it
/// addresses, the scope it needs, and the audit action it logs under.
/// Callers with different contracts (the farol data plane, the Void remote
/// plane) share the engine below but never each other's gate. One struct
/// instead of four parameters, so the engine stays under the argument
/// lint without an exception.
pub struct D1Access<'a> {
    pub project: &'a str,
    pub target: Option<&'a str>,
    pub scope: Scope,
    pub action: &'static str,
}
/// The [`d1_query`] engine with a caller-chosen gate and without the
/// single-statement rule: the migration status reads run on a read scope,
/// and the Void `d1/query` proxy runs whatever the CLI sends
/// (multi-statement included, like the platform, which forwards to D1 REST
/// batching) through [`d1_raw_unwrapped`], which never rewrites the SQL.
/// The write-scope warning above still applies — callers pick the narrowest
/// scope their contract allows, and Cello still has no per-statement
/// deadline, so only the lane and the row/byte caps bound a runaway query.
pub async fn d1_raw(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    sql: &str,
    max_rows: Option<u64>,
) -> Result<host_storage::d1::RawQueryResult, ApiError> {
    d1_raw_inner(
        state,
        access,
        gate,
        database,
        sql,
        max_rows,
        MAX_SQL_CHARS,
        true,
    )
    .await
}
/// The [`d1_raw`] engine without the `SELECT`-wrapping rewrite: the Void
/// `d1/query` proxy runs the CLI's SQL exactly as sent (trailing
/// semicolons, multi-statement input and trailing comments all execute
/// as-is). The SQL cap is the CLI's own `--file` import threshold, and the
/// row/byte caps still bound the page with `truncated` set on any cut.
pub async fn d1_raw_unwrapped(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    sql: &str,
    max_rows: Option<u64>,
) -> Result<host_storage::d1::RawQueryResult, ApiError> {
    d1_raw_inner(
        state,
        access,
        gate,
        database,
        sql,
        max_rows,
        VOID_QUERY_MAX_SQL,
        false,
    )
    .await
}
#[allow(clippy::too_many_arguments)]
async fn d1_raw_inner(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    sql: &str,
    max_rows: Option<u64>,
    max_sql: usize,
    wrap: bool,
) -> Result<host_storage::d1::RawQueryResult, ApiError> {
    validate_sql_capped(sql, max_sql)?;
    let resolved = resolve_scope(
        state,
        access,
        gate.project,
        gate.target,
        gate.scope,
        gate.action,
    )
    .await?;
    // A write-scope raw query is a source writer; the migration status reads
    // that share this engine run on a read scope and stay available.
    if gate.scope == Scope::ProjectDataWrite {
        crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    }
    let database = segment(database, "database")?.to_string();
    let sql = sql.to_string();
    let limit = max_rows
        .unwrap_or(RAW_QUERY_DEFAULT_ROWS)
        .clamp(1, host_storage::RAW_QUERY_MAX_ROWS as u64) as usize;
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    let task_action = gate.action;
    run_mutation(
        state,
        access,
        task_action,
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            // Slug lock first, environment lock second (see
            // `svc::live_env_guard`): the same order teardown uses. The sync
            // guard also serializes the per-target project materialization
            // against the `svc::d1_*` calls (two concurrent checkouts race on
            // the mirror's index.lock).
            let _sync = task_state.wal.sync().lock(&task_app.slug).await;
            let _live = svc::live_env_guard(
                &task_state.procs,
                &task_state.pool,
                &task_app.id,
                task_env.as_ref(),
            )
            .await?;
            let store = host_storage::TargetStore {
                app: &task_app,
                env: task_env.as_ref(),
            };
            if wrap {
                host_storage::d1_query_raw(
                    &task_state.config,
                    &task_state.pool,
                    store,
                    &database,
                    &sql,
                    limit,
                )
                .await
                .map_err(read_error)
            } else {
                host_storage::d1_query_raw_unwrapped(
                    &task_state.config,
                    &task_state.pool,
                    store,
                    &database,
                    &sql,
                    limit,
                )
                .await
                .map_err(read_error)
            }
        },
    )
    .await
}
/// A D1 write outcome for paths that must report tenant-SQL failures
/// honestly (the migration apply): infra failures stay scrubbed [`ApiError`]s,
/// while a tenant-SQL failure carries Cello's pre-scrubbed first stderr line
/// (bucket redacted at the source, see [`host_storage::d1::TenantSqlError`]).
/// The message is the tenant's own engine error about the tenant's own SQL —
/// the same line the platform echoes — never runner internals.
pub enum D1WriteError {
    Api(ApiError),
    Sql(String),
}

impl From<ApiError> for D1WriteError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl D1WriteError {
    /// Conservative mapping for callers that cannot quote SQL failures (their
    /// statements are runner-authored, so any failure is infra): the scrubbed
    /// store error, like every other backend failure.
    pub fn into_api(self) -> ApiError {
        match self {
            Self::Api(error) => error,
            Self::Sql(_) => ApiError::internal("data store unavailable"),
        }
    }
}

/// Read-path error mapping: the engine's own refusal about the tenant's SQL
/// quotes back as a 400 (bad SQL stays the tenant's to fix — `db execute
/// --remote` prints the line). Runner-authored short refusals (`unknown
/// table`, the missing source) stay honest 404s, and a missing-table engine
/// line that missed the typed carrier still reads as its bare fragment,
/// never the chain. Everything else (config paths, the spool file, node
/// addresses, S3 and lease errors — including S3's own "not found" text)
/// scrubs to the generic store error instead of leaking the whole chain
/// through a `not_found` match. The full chain stays in the runner log.
fn read_error(error: anyhow::Error) -> ApiError {
    if let Some(line) = host_storage::tenant_sql_message(&error) {
        return ApiError::bad(line);
    }
    // A declared database whose cell was never opened is "no tables yet",
    // not a failed read: an honest 404 the status path renders as an empty
    // applied set (and the query proxy passes through as-is).
    if host_storage::d1::unopened_database(&error) {
        return ApiError::not_found("database has not been opened yet");
    }
    let msg = format!("{error:#}");
    // The table name here is the tenant's own input (or the engine's own
    // fragment below it), never a path — but cap both before echoing.
    if msg.starts_with("unknown table") {
        let mut honest = msg;
        honest.truncate(200);
        return ApiError::not_found(honest);
    }
    if let Some(index) = msg.find("no such table") {
        let mut fragment = msg[index..].to_string();
        fragment.truncate(200);
        return ApiError::not_found(fragment);
    }
    if msg.contains("no deployed source") {
        return ApiError::not_found("no deployed source — push to main first");
    }
    scrub_error(ApiError::internal(msg))
}

/// The tenant-safe half of a raw Cello failure: the pre-scrubbed engine line
/// when the chain carries one, so migration failures read as the constraint
/// or syntax error they are. Anything else is a runner/fleet internal
/// (config paths, spool file, node addresses, S3 and lease errors) and
/// becomes the generic store error, so a bucket or address in the chain
/// cannot reach the tenant. The full chain stays in the runner log.
fn write_error(error: anyhow::Error) -> D1WriteError {
    if let Some(line) = host_storage::tenant_sql_message(&error) {
        return D1WriteError::Sql(line);
    }
    D1WriteError::Api(scrub_error(ApiError::internal(format!("{error:#}"))))
}

/// Run several independent statements in one `cello d1 execute --batch`
/// call: one subprocess and one transaction. The Void migration apply runs
/// one migration file per call, so a failed file applies nothing (the
/// worker's `db.batch()` has the same per-file atomicity). Lane, locks and
/// audit are the same as [`d1_raw`]; the scope and action are the caller's.
pub async fn d1_batch(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    stmts: Vec<String>,
) -> Result<(), D1WriteError> {
    let resolved = resolve_scope(
        state,
        access,
        gate.project,
        gate.target,
        gate.scope,
        gate.action,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let database = segment(database, "database")?.to_string();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    let task_action = gate.action;
    run_mutation(
        state,
        access,
        task_action,
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let _sync = task_state.wal.sync().lock(&task_app.slug).await;
            let _live = svc::live_env_guard(
                &task_state.procs,
                &task_state.pool,
                &task_app.id,
                task_env.as_ref(),
            )
            .await?;
            host_storage::d1_exec_batch_raw(
                &task_state.config,
                &task_state.pool,
                host_storage::TargetStore {
                    app: &task_app,
                    env: task_env.as_ref(),
                },
                &database,
                &stmts,
            )
            .await
            .map_err(write_error)
        },
    )
    .await
}

/// Run whole SQL as-is in one `cello d1 execute --file` call: the worker's
/// `db.exec()` fallback for compound bodies the splitter cannot divide
/// (trigger bodies hide inner semicolons, so the batch path's
/// single-statement prepare refuses them). The SQL rides a file, never the
/// argv. Lane, locks and audit are the same as [`d1_batch`]; the scope and
/// action are the caller's.
pub async fn d1_exec(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    sql: &str,
) -> Result<(), D1WriteError> {
    validate_sql_capped(sql, D1_EXEC_MAX_SQL)?;
    let resolved = resolve_scope(
        state,
        access,
        gate.project,
        gate.target,
        gate.scope,
        gate.action,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let database = segment(database, "database")?.to_string();
    let sql = sql.to_string();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    let task_action = gate.action;
    run_mutation(
        state,
        access,
        task_action,
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let _sync = task_state.wal.sync().lock(&task_app.slug).await;
            let _live = svc::live_env_guard(
                &task_state.procs,
                &task_state.pool,
                &task_app.id,
                task_env.as_ref(),
            )
            .await?;
            host_storage::d1_exec_sql_raw(
                &task_state.config,
                &task_state.pool,
                host_storage::TargetStore {
                    app: &task_app,
                    env: task_env.as_ref(),
                },
                &database,
                &sql,
            )
            .await
            .map_err(write_error)
        },
    )
    .await
}
/// Replay one dump file as-is in one `cello d1 execute --file` call: the
/// snapshot-restore lane. Unlike [`d1_exec`] this is bounded by the
/// snapshot byte cap, not the 1 MiB statement cap — a restorable dump is
/// routinely bigger than one statement. The cap is checked from the file
/// size before any backend runs, and the dump streams spool-to-spool
/// without ever buffering whole in memory. The existing tables are dropped
/// first (inside the same slug lock and mutation lane), so the dump's own
/// `CREATE TABLE` statements land on an empty database. Lane, locks and
/// audit are the same as [`d1_exec`]; the scope and action are the caller's.
pub async fn d1_exec_dump_file(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    dump: &std::path::Path,
    max_bytes: u64,
) -> Result<(), D1WriteError> {
    check_dump_size(dump, max_bytes)?;
    let resolved = resolve_scope(
        state,
        access,
        gate.project,
        gate.target,
        gate.scope,
        gate.action,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let database = segment(database, "database")?.to_string();
    let dump = dump.to_path_buf();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    let task_action = gate.action;
    run_mutation(
        state,
        access,
        task_action,
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let _sync = task_state.wal.sync().lock(&task_app.slug).await;
            let _live = svc::live_env_guard(
                &task_state.procs,
                &task_state.pool,
                &task_app.id,
                task_env.as_ref(),
            )
            .await?;
            host_storage::d1_restore_dump_file(
                &task_state.config,
                &task_state.pool,
                host_storage::TargetStore {
                    app: &task_app,
                    env: task_env.as_ref(),
                },
                &database,
                &dump,
            )
            .await
            .map_err(write_error)
        },
    )
    .await
}

/// Pure size gate for dump files: metadata only, never a read, so a dump
/// past the snapshot cap refuses before any backend (or buffer) runs.
/// Empty dumps refuse too — there is nothing to replay.
fn check_dump_size(dump: &std::path::Path, max_bytes: u64) -> Result<(), D1WriteError> {
    let len = std::fs::metadata(dump).map(|m| m.len()).map_err(|e| {
        tracing::warn!(error = %format!("{e:#}"), "restore dump unreadable");
        D1WriteError::Api(ApiError::internal("internal error"))
    })?;
    if len == 0 {
        return Err(ApiError::bad("snapshot dump is empty").into());
    }
    if len > max_bytes {
        return Err(ApiError::bad("snapshot too large to restore; slim the database first").into());
    }
    Ok(())
}

/// Export one D1 to a dump file inside the mutation lane with the slug lock
/// held: the pre-apply snapshot reads the tenant's own database through the
/// same checkout serialization and per-owner lane as every other D1 call,
/// so it cannot race a concurrent data-plane checkout or run unbounded
/// beside other applies.
pub async fn d1_export_snapshot(
    state: &AppState,
    access: &Access,
    gate: D1Access<'_>,
    database: &str,
    out: &std::path::Path,
) -> Result<(), ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        gate.project,
        gate.target,
        gate.scope,
        gate.action,
    )
    .await?;
    let database = segment(database, "database")?.to_string();
    let out = out.to_path_buf();
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    let task_action = gate.action;
    run_mutation(
        state,
        access,
        task_action,
        &resolved.app.id,
        &resolved.app.user_id,
        resolved.target_id.as_deref(),
        move || async move {
            let _sync = task_state.wal.sync().lock(&task_app.slug).await;
            let _live = svc::live_env_guard(
                &task_state.procs,
                &task_state.pool,
                &task_app.id,
                task_env.as_ref(),
            )
            .await?;
            host_storage::d1_export_dump(
                &task_state.config,
                &task_state.pool,
                host_storage::TargetStore {
                    app: &task_app,
                    env: task_env.as_ref(),
                },
                &database,
                &out,
            )
            .await
            .map_err(svc::error)
            .map_err(scrub_error)
        },
    )
    .await
}

/// Durable Object class names bound in the deployed config. Needs
/// `project:data:read` on the addressed target.
pub async fn do_classes(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<DoClasses, ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.do.read",
    )
    .await?;
    let mut classes = svc::list(state, &resolved.app.id, resolved.env.as_ref())
        .await
        .map_err(scrub_error)?
        .into_iter()
        .filter(|item| item.kind == "do")
        .map(|item| item.name)
        .collect::<Vec<_>>();
    classes.sort();
    Ok(DoClasses { classes })
}

/// Durable Object inspection for one class: instance ids (capped before
/// probing) plus each handler's own `?read=1` preview. The preview is a
/// convention, not a guarantee — see the host docs. Needs `project:data:read`.
/// There is no mutation surface.
pub async fn do_inspect(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    class: &str,
) -> Result<DoInspect, ApiError> {
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.do.read",
    )
    .await?;
    let class = segment(class, "class")?;
    if class.starts_with('-') {
        return Err(ApiError::bad("invalid class"));
    }
    let store = host_storage::TargetStore {
        app: &resolved.app,
        env: resolved.env.as_ref(),
    };
    let (preview, truncated) = host_storage::do_instances(
        &state.config,
        &state.pool,
        store,
        class,
        host_storage::durable::DO_PROBE_CAP,
    )
    .await
    .map_err(svc::error)
    .map_err(scrub_error)?;
    Ok(DoInspect {
        class_name: class.to_string(),
        instances: preview.instances,
        truncated,
    })
}

/// R2 bucket names bound in the deployed config. Needs `project:data:read`.
pub async fn r2_buckets(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<R2Buckets, ApiError> {
    let resolved = resolve_scope(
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
        .map_err(scrub_error)?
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
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.r2.read",
    )
    .await?;
    let bucket = segment(bucket, "bucket")?;
    if !r2_host::r2_bucket_ok(bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    let prefix = match prefix.filter(|p| !p.trim().is_empty()) {
        None => String::new(),
        Some(p) => segment(p, "prefix")?.to_string(),
    };
    if !r2_host::r2_prefix_ok(&prefix) {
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
    .map_err(scrub_error)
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
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.r2.read",
    )
    .await?;
    let bucket = segment(bucket, "bucket")?;
    let key = segment(key, "key")?;
    if !r2_host::r2_bucket_ok(bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    if !r2_host::r2_key_ok(key) {
        return Err(ApiError::bad("invalid key"));
    }
    svc::r2::r2_get(state, &resolved.app.id, resolved.env.as_ref(), bucket, key)
        .await
        .map_err(scrub_error)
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
    let resolved = match resolve_scope(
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
    let bucket = match segment(bucket, "bucket") {
        Ok(bucket) => bucket,
        Err(e) => return e.into_response(),
    };
    let key = match segment(key, "key") {
        Ok(key) => key,
        Err(e) => return e.into_response(),
    };
    if !r2_host::r2_bucket_ok(bucket) {
        return ApiError::bad("invalid bucket").into_response();
    }
    if !r2_host::r2_key_ok(key) {
        return ApiError::bad("invalid key").into_response();
    }
    let guard = match take_transfer_slot(&resolved.app.user_id) {
        Ok(guard) => guard,
        Err(e) => return e.into_response(),
    };
    let cap = (state.config.farol_r2_upload_cap as i64).max(host_storage::r2::R2_RAW_CAP);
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
        Err(e) => return scrub_error(e).into_response(),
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
    spawn_transfer_watchdog(
        shared.clone(),
        streamed.pid,
        watchdog_deadline(streamed.size),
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
    let resolved = match resolve_scope(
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
    let bucket = match segment(bucket, "bucket") {
        Ok(bucket) => bucket.to_string(),
        Err(e) => return e.into_response(),
    };
    let key = match segment(key, "key") {
        Ok(key) => key.to_string(),
        Err(e) => return e.into_response(),
    };
    if !r2_host::r2_bucket_ok(&bucket) {
        return ApiError::bad("invalid bucket").into_response();
    }
    if !r2_host::r2_key_ok(&key) {
        return ApiError::bad("invalid key").into_response();
    }
    let content_type = match content_type {
        Some(value) if !r2_host::r2_header_ok(value) => {
            return ApiError::bad("invalid content type").into_response();
        }
        value => value.map(str::to_string),
    };
    let guard = match take_transfer_slot(&resolved.app.user_id) {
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
    guard: LaneGuard,
) -> Response {
    if let Err(e) = crate::service::fence::require_writable(&state.pool, &app.id).await {
        return e.into_response();
    }
    let cap = state.config.farol_r2_upload_cap;
    let pool = state.pool.clone();
    let access = access.clone();
    let state = state.clone();
    let project = app.id.clone();
    let dir = exec::work_root(&state.config).join("r2-upload");
    let res_key = key.clone();
    let task = tokio::spawn(async move {
        let _guard = guard;
        audit_data(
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
            let store = host_storage::TargetStore {
                app: &app,
                env: env.as_ref(),
            };
            let stored = AssertUnwindSafe(host_storage::r2_put(
                &state.config,
                &state.pool,
                store,
                &bucket,
                &key,
                content_type.as_deref(),
                &dest,
            ))
            .catch_unwind()
            .await
            .map_err(|_| ApiError::internal("data mutation task failed"))
            .and_then(|inner| inner.map_err(svc::error))
            .map_err(scrub_error);
            let _ = tokio::fs::remove_file(&dest).await;
            match stored {
                Ok(()) => Ok(bytes),
                Err(e) => Err(e.into_response()),
            }
        }
        .await;
        let word = if outcome.is_ok() { "ok" } else { "failed" };
        audit_data(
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
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.r2.delete",
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let bucket = segment(bucket, "bucket")?.to_string();
    let key = segment(key, "key")?.to_string();
    if !r2_host::r2_bucket_ok(&bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    if !r2_host::r2_key_ok(&key) {
        return Err(ApiError::bad("invalid key"));
    }
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    run_mutation(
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
            .map_err(scrub_error)?;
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
    let resolved = resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataWrite,
        "data.r2.delete",
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &resolved.app.id).await?;
    let bucket = segment(bucket, "bucket")?.to_string();
    if !r2_host::r2_bucket_ok(&bucket) {
        return Err(ApiError::bad("invalid bucket"));
    }
    if keys.is_empty() || keys.len() > host_storage::r2::R2_DELETE_LIMIT {
        return Err(ApiError::bad("1 to 100 keys per call"));
    }
    let mut clean = Vec::with_capacity(keys.len());
    for key in &keys {
        let key = segment(key, "key")?;
        if !r2_host::r2_key_ok(key) {
            return Err(ApiError::bad("invalid key"));
        }
        clean.push(key.to_string());
    }
    let task_state = state.clone();
    let task_app = resolved.app.clone();
    let task_env = resolved.env.clone();
    run_mutation(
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
            .map_err(scrub_error)?;
            Ok(MutationResult {
                ok: true,
                deleted: deleted as u64,
            })
        },
    )
    .await
}

/// MCP surface: the same [`d1_query`] the REST route serves, so HTTP and
/// MCP cannot disagree on scope, caps, or read-only enforcement.
pub(crate) mod mcp {
    use super::*;

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct D1QueryArgs {
        pub project_id: String,
        pub database: String,
        pub sql: String,
        #[serde(default)]
        pub target: Option<String>,
        #[serde(default)]
        pub max_rows: Option<u64>,
    }

    pub async fn d1_query(
        state: &AppState,
        access: &Access,
        args: D1QueryArgs,
    ) -> Result<host_storage::d1::RawQueryResult, ApiError> {
        super::d1_query(
            state,
            access,
            &args.project_id,
            args.target.as_deref(),
            &args.database,
            &args.sql,
            args.max_rows,
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// Handlers (thin adapters over the shared callbacks above)
// ---------------------------------------------------------------------------

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/d1",
    params(("project_id" = String, Path, description = "Project id"), TargetQuery),
    responses((status = 200, description = "D1 databases bound in the deployed config", body = D1Databases), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
async fn list_databases_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<D1Databases>, ApiError> {
    list_databases(&state, &access, &project_id, query.target.as_deref())
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/tables",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    responses((status = 200, description = "D1 tables with row counts", body = host_storage::d1::D1Tables), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
async fn list_tables_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<host_storage::d1::D1Tables>, ApiError> {
    d1_tables(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/tables/{table}/schema",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        ("table" = String, Path, description = "Table name"),
        TargetQuery
    ),
    responses((status = 200, description = "One D1 table's schema", body = host_storage::d1::D1TableSchemaRaw), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
async fn table_schema_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database, table)): Path<(String, String, String)>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<host_storage::d1::D1TableSchemaRaw>, ApiError> {
    d1_schema(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
        &table,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/tables/{table}/rows",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        ("table" = String, Path, description = "Table name"),
        TargetQuery
    ),
    request_body = host_storage::d1::D1RowsBody,
    responses((status = 200, description = "One page of D1 rows", body = host_storage::d1::D1Rows), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
async fn table_rows_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database, table)): Path<(String, String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<host_storage::d1::D1RowsBody>,
) -> Result<Json<host_storage::d1::D1Rows>, ApiError> {
    d1_rows(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
        &table,
        body,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/write",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    request_body = host_storage::d1::D1WriteBody,
    responses((status = 200, description = "Curated D1 write outcome", body = MutationResult), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
async fn d1_write_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<host_storage::d1::D1WriteBody>,
) -> Result<Json<MutationResult>, ApiError> {
    d1_write_op(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
        body,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/delete-rows",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    request_body = host_storage::d1::D1DeleteRowsBody,
    responses((status = 200, description = "D1 delete-rows outcome", body = MutationResult), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
async fn d1_delete_rows_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<host_storage::d1::D1DeleteRowsBody>,
) -> Result<Json<MutationResult>, ApiError> {
    d1_delete_rows(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
        body,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/data/d1/{database}/query",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("database" = String, Path, description = "D1 database binding"),
        TargetQuery
    ),
    request_body = D1QueryBody,
    responses((status = 200, description = "One raw statement's capped rows", body = host_storage::d1::RawQueryResult), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
async fn d1_query_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, database)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
    Json(body): Json<D1QueryBody>,
) -> Result<Json<host_storage::d1::RawQueryResult>, ApiError> {
    d1_query(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &database,
        &body.sql,
        body.max_rows,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/do",
    params(("project_id" = String, Path, description = "Project id"), TargetQuery),
    responses((status = 200, description = "Durable Object classes bound in the deployed config", body = DoClasses), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
async fn list_classes_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<DoClasses>, ApiError> {
    do_classes(&state, &access, &project_id, query.target.as_deref())
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/do/{class}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("class" = String, Path, description = "Durable Object class name"),
        TargetQuery
    ),
    responses((status = 200, description = "Read-only Durable Object inspection", body = DoInspect), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
async fn inspect_class_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, class)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<DoInspect>, ApiError> {
    do_inspect(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &class,
    )
    .await
    .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/r2",
    params(("project_id" = String, Path, description = "Project id"), TargetQuery),
    responses((status = 200, description = "R2 buckets bound in the deployed config", body = R2Buckets), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
async fn list_buckets_handler(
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
async fn list_objects_handler(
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
struct ObjectQuery {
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
async fn get_object_handler(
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
async fn download_handler(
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
async fn upload_handler(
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
async fn delete_object_handler(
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
async fn delete_many_handler(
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
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::service::mutation_gate::test_gate::{self, Stage};

    /// Serializes every test that holds a process-global concurrency lane
    /// (transfer or mutation) across a pause or a detached completion. The
    /// shedding tests and the migration-gate tests share this lock, so a
    /// detached upload from one test cannot exhaust another test's global cap.
    static LANE_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    /// A real grant minted in runner SQLite, authenticated back to an
    /// [`Access`] exactly as the bearer middleware resolves it.
    async fn grant_access(
        pool: &sqlx::SqlitePool,
        scopes: &[Scope],
        resource: authority::Resource,
    ) -> Access {
        let principal = crate::models::new_id();
        authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("grant authenticates")
    }

    async fn seed_app(pool: &sqlx::SqlitePool, slug: &str, port: i64) -> App {
        let cfg = crate::config::config_for_tests();
        crate::db::create_app(
            pool,
            &cfg,
            crate::db::NewApp {
                name: slug,
                slug,
                user_id: "local",
                subdomain: &format!("{slug}.localhost"),
                listen: port,
                internal: port + 1,
            },
        )
        .await
        .expect("seed app")
    }

    async fn harness_with_targets() -> (Harness, App, String, String) {
        let harness = Harness::new().await;
        crate::deployment_target::store::apply_schema(&harness.state.pool)
            .await
            .expect("targets schema");
        let app = seed_app(&harness.state.pool, "shop", 31000).await;
        let production = deployment_target::ensure_production_target(&harness.state.pool, &app.id)
            .await
            .expect("production target");
        let preview = deployment_target::ensure_preview_target(
            &harness.state.pool,
            &app.id,
            "refs/heads/feat",
        )
        .await
        .expect("preview target");
        (harness, app, production.id, preview.id)
    }

    async fn guard(
        harness: &Harness,
        app: &App,
        env: Option<&Environment>,
    ) -> Result<Option<tokio::sync::OwnedRwLockReadGuard<()>>, ApiError> {
        svc::live_env_guard(&harness.state.procs, &harness.state.pool, &app.id, env).await
    }

    #[tokio::test]
    async fn live_env_guard_fails_closed() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let env = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        // Live row, no mark: a held guard.
        assert!(guard(&harness, &app, Some(&env)).await.is_ok());
        // Production needs no lock.
        assert!(guard(&harness, &app, None).await.expect("prod").is_none());
        // The teardown mark refuses even with the row present.
        crate::host::supervisor::mark_env_teardown(&harness.state.procs, &env.id).await;
        assert!(matches!(
            guard(&harness, &app, Some(&env)).await,
            Err(ApiError::NotFound(_))
        ));
        harness.finish().await;
    }

    #[tokio::test]
    async fn live_env_guard_refuses_a_deleted_row() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let env = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        assert!(guard(&harness, &app, Some(&env)).await.is_ok());
        crate::db::delete_environment_row(&harness.state.pool, &env.id)
            .await
            .expect("delete row");
        assert!(matches!(
            guard(&harness, &app, Some(&env)).await,
            Err(ApiError::NotFound(_))
        ));
        harness.finish().await;
    }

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
        crate::host::supervisor::mark_env_teardown(&harness.state.procs, &env.id).await;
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

    /// A process that exits 0 on SIGTERM while advertising the strict drain
    /// proof, so quiesce's Preserve-request fallback certifies the stop.
    async fn drain_child() -> tokio::process::Child {
        use tokio::io::AsyncBufReadExt;
        let mut child = tokio::process::Command::new("sh")
            .args([
                "-c",
                "trap 'exit 0' TERM; echo ready; while :; do sleep 0.1; done",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("drain child");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        assert_eq!(
            lines.next_line().await.expect("ready read").as_deref(),
            Some("ready")
        );
        child
    }

    /// The committed `cello` seam fixture, linked into its own dir so each
    /// invocation is recorded. With a `hold` fifo armed, a put/delete writes
    /// `held` and blocks inside the verb until the test releases it.
    struct FakeBackend {
        dir: std::path::PathBuf,
    }

    impl FakeBackend {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("noite-fake-r2-{}", crate::models::new_id()));
            std::fs::create_dir_all(&dir).expect("fake backend dir");
            let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/fake-cello-r2.sh");
            #[cfg(unix)]
            std::os::unix::fs::symlink(fixture, dir.join("cello")).expect("cello link");
            #[cfg(not(unix))]
            std::fs::copy(fixture, dir.join("cello")).expect("cello copy");
            Self { dir }
        }

        fn bin(&self) -> String {
            self.dir.join("cello").to_string_lossy().into_owned()
        }

        /// Make the next invocation fail with `message` on stderr and exit 1:
        /// the child ran, so its remote outcome is not a positive
        /// acknowledgement and the durable intent must stay armed.
        fn fail_next(&self, message: &str) {
            std::fs::write(self.dir.join("fail-next"), message).expect("fail-next fixture");
        }

        /// Arm the in-call barrier for the next fake put/delete.
        fn hold(&self) {
            let path = self.dir.join("hold");
            let raw = std::ffi::CString::new(path.to_str().expect("utf8")).expect("fifo path");
            // SAFETY: `raw` is a NUL-terminated path in an existing dir.
            assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        }

        /// The fake entered a held put/delete: it wrote `held` and closed.
        async fn wait_held(&self) {
            let path = self.dir.join("hold");
            tokio::task::spawn_blocking(move || std::fs::read_to_string(path).expect("held line"))
                .await
                .expect("held read task");
        }

        /// Let the held fake finish the verb.
        async fn release(&self) {
            let path = self.dir.join("hold");
            tokio::task::spawn_blocking(move || {
                std::fs::write(path, b"x\n").expect("release line")
            })
            .await
            .expect("release task");
        }

        /// Verbs the fake completed successfully (`<verb> ok` lines).
        fn completed(&self) -> String {
            std::fs::read_to_string(self.dir.join("completed.log")).unwrap_or_default()
        }

        fn invocations(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("invocations.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    impl Drop for FakeBackend {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn harness_with_fake(fake: &FakeBackend) -> Harness {
        Harness::with_config(|cfg| {
            cfg.cello_bin = fake.bin();
            cfg.credentials = crate::host::credentials::Credentials::Root {
                reason: "the fake cello owns the backend".into(),
            };
        })
        .await
    }

    async fn seed_owned_app(pool: &sqlx::SqlitePool, slug: &str, owner: &str, listen: i64) -> App {
        let cfg = crate::config::config_for_tests();
        crate::db::create_app(
            pool,
            &cfg,
            crate::db::NewApp {
                name: slug,
                slug,
                user_id: owner,
                subdomain: &format!("{slug}.localhost"),
                listen,
                internal: listen + 1,
            },
        )
        .await
        .expect("seed app")
    }

    async fn quiesce_or_panic(
        h: &Harness,
        admin: &Access,
        project: &str,
        key: &str,
    ) -> crate::service::fence::QuiesceOutcome {
        crate::service::fence::quiesce(&h.state, admin, project, key)
            .await
            .expect("quiesce call")
    }

    #[tokio::test]
    async fn admitted_upload_keeps_certification_pending_until_it_drains() {
        let _serial = LANE_SERIAL.lock().await;
        let fake = FakeBackend::new();
        fake.hold();
        let h = harness_with_fake(&fake).await;
        let app = seed_owned_app(&h.state.pool, "drain-upload", "drain-upload-owner", 31100).await;
        crate::host::supervisor::test_insert_child(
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
        // The real child is blocked inside `cello r2 put`; dropping the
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

        fake.release().await;
        watch.finished.notified().await;
        let calls = fake.invocations();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].starts_with("r2 put "), "{calls:?}");
        let completed = fake.completed();
        assert!(completed.contains("put ok"), "{completed}");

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
        let fake = FakeBackend::new();
        fake.hold();
        let h = harness_with_fake(&fake).await;
        let app = seed_owned_app(&h.state.pool, "drain-legacy", "drain-legacy-owner", 31140).await;
        crate::host::supervisor::test_insert_child(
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

        fake.release().await;
        watch.finished.notified().await;
        let calls = fake.invocations();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].starts_with("r2 put "), "{calls:?}");
        let completed = fake.completed();
        assert!(completed.contains("put ok"), "{completed}");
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
        let fake = FakeBackend::new();
        fake.hold();
        let h = harness_with_fake(&fake).await;
        let app = seed_owned_app(&h.state.pool, "drain-delete", "drain-delete-owner", 31110).await;
        crate::host::supervisor::test_insert_child(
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

        fake.release().await;
        watch.finished.notified().await;
        let calls = fake.invocations();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].starts_with("r2 delete "), "{calls:?}");
        let completed = fake.completed();
        assert!(completed.contains("delete ok"), "{completed}");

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
        let fake = FakeBackend::new();
        let h = harness_with_fake(&fake).await;
        let app = seed_owned_app(&h.state.pool, "post-fence", "post-fence-owner", 31120).await;
        let other =
            seed_owned_app(&h.state.pool, "post-fence-other", "post-fence-other", 31130).await;
        crate::host::supervisor::test_insert_child(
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
        let calls = fake.invocations();
        assert!(
            calls.is_empty(),
            "a post-fence request must not reach cello: {calls:?}"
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
        let fake = FakeBackend::new();
        let h = harness_with_fake(&fake).await;
        let app = seed_owned_app(
            &h.state.pool,
            "intent-success",
            "intent-success-owner",
            31220,
        )
        .await;
        crate::host::supervisor::test_insert_child(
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
        let calls = fake.invocations();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].starts_with("r2 put "), "{calls:?}");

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
        let fake = FakeBackend::new();
        let h = harness_with_fake(&fake).await;
        let app = seed_owned_app(
            &h.state.pool,
            "intent-pending",
            "intent-pending-owner",
            31240,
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
        // A real child boundary whose result is not a definitive success:
        // the fake reports a backend failure, so the row must remain armed.
        fake.fail_next("backend exploded");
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

    async fn seed_preview_env(
        pool: &sqlx::SqlitePool,
        cfg: &crate::config::Config,
        app: &App,
        label: &str,
        git_ref: &str,
    ) -> crate::models::Environment {
        crate::db::create_environment(
            pool,
            cfg,
            crate::db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label,
                kind: crate::models::EnvironmentKind::Branch,
                git_ref,
                created_by: "test",
                listen: 31020,
                internal: 31021,
            },
        )
        .await
        .expect("preview environment")
    }

    fn data_scopes() -> Vec<Scope> {
        vec![Scope::ProjectDataRead, Scope::ProjectDataWrite]
    }

    #[test]
    fn single_statements_validate() {
        // Any single statement validates: the gate is the data:write scope,
        // not the text shape.
        for sql in [
            "SELECT * FROM orders",
            "  select id from t where x = 1",
            "WITH x AS (SELECT 1) DELETE FROM t",
            "PRAGMA table_info(t)",
            "EXPLAIN DELETE FROM t",
            "(SELECT 1)",
            "-- a leading comment\nSELECT 1",
        ] {
            assert!(validate_sql(sql).is_ok(), "{sql}");
        }
        // Stacked statements, empty input, and over-long text are rejected
        // outright.
        for sql in ["SELECT 1; SELECT 2", "SELECT 'a;b'", "", "   "] {
            assert!(validate_sql(sql).is_err(), "{sql:?}");
        }
        assert!(validate_sql(&"SELECT 1 ".repeat(4096)).is_err());
    }

    #[test]
    fn write_failures_scrub_runner_internals() {
        // Non-engine chains (paths, node addresses, S3 errors) become the
        // generic store error — never quoted text — while an engine line
        // in the chain quotes back.
        for message in [
            "cello d1 failed: d1 database \"db\" `migrations_dir` escapes the project directory: /data/runner/projects/slug/…",
            "cello d1 failed: read /tmp/noite-void-exec-123-0.sql: no such file",
            "cello d1 failed: reach the database at http://10.0.0.4:8032/runtime/scope: refused",
            "cello d1 failed: s3: NoSuchBucket: my-bucket (bucket not found)",
        ] {
            let outcome = write_error(anyhow::anyhow!("{message}"));
            let D1WriteError::Api(error) = outcome else {
                panic!("runner-internal failure must scrub, got SQL passthrough: {message}");
            };
            assert_eq!(error.to_string(), "data store unavailable", "{message}");
        }
        // An engine line anywhere in the chain quotes back as the SQL failure.
        let tenant =
            host_storage::d1::TenantSqlError::new("D1_ERROR: no such table: t".to_string());
        let outcome = write_error(
            anyhow::Error::new(tenant).context("cello d1 failed: D1_ERROR: no such table: t"),
        );
        let D1WriteError::Sql(line) = outcome else {
            panic!("engine failure must quote back, got scrubbed store error");
        };
        assert_eq!(line, "D1_ERROR: no such table: t");
    }

    /// The real response boundary: status plus the client-visible body text
    /// (what `db execute --remote` prints for the query path).
    fn read_error_body(error: ApiError) -> (StatusCode, String) {
        let response = error.into_response();
        let status = response.status();
        let bytes =
            tokio_test_block_on(axum::body::to_bytes(response.into_body(), 1024)).expect("body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[test]
    fn read_errors_quote_engine_lines_as_400() {
        // The engine's own refusal about the tenant's SQL quotes back as a
        // 400 — the line `db execute --remote` prints — through the same
        // shape both the farol raw query and the Void `/d1/query` proxy
        // return (both map through `read_error` into `into_response`).
        let tenant =
            host_storage::d1::TenantSqlError::new("D1_ERROR: SELEC 1: syntax error".to_string());
        let error =
            anyhow::Error::new(tenant).context("cello d1 failed: D1_ERROR: SELEC 1: syntax error");
        let (status, body) = read_error_body(read_error(error));
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("D1_ERROR: SELEC 1"), "{body}");
        assert!(!body.contains("cello d1 failed"), "{body}");
    }

    #[test]
    fn read_errors_scrub_internals_and_stay_honest_on_missing_tables() {
        // Runner/fleet internals scrub to the generic store error —
        // including S3's own "not found" text, which must not become a 404
        // leak of the bucket or the chain around it.
        for message in [
            "cello d1 failed: d1 database \"db\" `migrations_dir` escapes the project directory: /data/runner/projects/slug/…",
            "cello d1 failed: read /tmp/noite-void-exec-123-0.sql: no such file",
            "cello d1 failed: reach the database at http://10.0.0.4:8032/runtime/scope: refused",
            "cello d1 failed: s3: NoSuchBucket: my-bucket (bucket not found)",
        ] {
            let (status, body) = read_error_body(read_error(anyhow::anyhow!("{message}")));
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{message}");
            assert_eq!(body, "data store unavailable", "{message}");
        }
        // Runner-authored refusals stay honest 404s without paths.
        let (status, body) = read_error_body(read_error(anyhow::anyhow!("unknown table t")));
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "unknown table t");
        let (status, body) = read_error_body(read_error(anyhow::anyhow!(
            "no deployed source — push to main first"
        )));
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "no deployed source — push to main first");
        // A missing-table line that missed the typed carrier still reads as
        // its bare fragment, never the chain around it.
        let (status, body) = read_error_body(read_error(anyhow::anyhow!(
            "cello d1 failed: D1_ERROR: no such table: foo"
        )));
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "no such table: foo");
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
    fn route_budgets_cover_slow_backends() {
        use axum::http::Method;
        // Slow bodies and mutations get budgets above the 15 s default on canonical /api/v1
        // and legacy /v1.
        for prefix in ["/v1", "/api/v1"] {
            assert_eq!(
                route_budget(
                    &Method::PUT,
                    &format!("{prefix}/projects/p/data/r2/b/object")
                ),
                UPLOAD_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::GET,
                    &format!("{prefix}/projects/p/data/r2/b/object/raw")
                ),
                DOWNLOAD_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::POST,
                    &format!("{prefix}/projects/p/data/d1/db/write")
                ),
                D1_MUTATION_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::POST,
                    &format!("{prefix}/projects/p/data/d1/db/delete-rows")
                ),
                D1_MUTATION_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::POST,
                    &format!("{prefix}/projects/p/data/d1/db/query")
                ),
                D1_MUTATION_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::DELETE,
                    &format!("{prefix}/projects/p/data/r2/b/object")
                ),
                R2_DELETE_BUDGET
            );
            assert_eq!(
                route_budget(
                    &Method::POST,
                    &format!("{prefix}/projects/p/data/r2/b/delete")
                ),
                R2_DELETE_BUDGET
            );
        }
        assert!(UPLOAD_BUDGET.as_secs() > 15);
        assert!(DOWNLOAD_BUDGET.as_secs() > 15);
        // … everything else keeps the 15 s edge default.
        assert_eq!(
            route_budget(&Method::GET, "/api/v1/projects/p/data/d1"),
            Duration::from_secs(15)
        );
        assert_eq!(
            route_budget(&Method::POST, "/api/v1/mcp"),
            Duration::from_secs(15)
        );
        assert_eq!(
            route_budget(&Method::GET, "/api/v1/projects/p/data/r2/b/object"),
            Duration::from_secs(15)
        );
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

    fn tokio_test_block_on<F>(future: F) -> F::Output
    where
        F: Future,
    {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(future)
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

    #[test]
    fn query_row_cap_fits_the_byte_budget() {
        let columns = vec!["id".to_string(), "blob".to_string()];
        let rows = vec![
            vec![Some("1".to_string()), Some("x".repeat(100))],
            vec![Some("2".to_string()), Some("y".repeat(100))],
        ];
        let (kept, truncated) = host_storage::d1::fit_query_rows(&columns, rows.clone(), 150);
        assert_eq!(kept.len(), 1);
        assert!(truncated);
        let (kept, truncated) = host_storage::d1::fit_query_rows(&columns, rows, 1_000_000);
        assert_eq!(kept.len(), 2);
        assert!(!truncated);
    }

    #[tokio::test]
    async fn project_grant_reaches_every_target_with_its_own_storage() {
        let (harness, app, production, preview) = harness_with_targets().await;
        let other = seed_app(&harness.state.pool, "other", 31010).await;
        let seeded = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let state = &harness.state;
        // The production default resolves without a target pin; the explicit
        // production row resolves pinned to it.
        let resolved = resolve_scope(
            state,
            &access,
            &app.id,
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await
        .expect("project grant resolves production");
        assert_eq!(resolved.app.id, app.id);
        assert_eq!(resolved.target_id, None);
        let resolved = resolve_scope(
            state,
            &access,
            &app.id,
            Some(production.as_str()),
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await
        .expect("explicit production row resolves");
        assert_eq!(resolved.target_id.as_deref(), Some(production.as_str()));
        // A preview row resolves pinned to the preview's own storage
        // (stack spec §4.2): never the production bucket.
        let resolved = resolve_scope(
            state,
            &access,
            &app.id,
            Some(preview.as_str()),
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await
        .expect("project grant resolves its preview");
        assert_eq!(resolved.target_id.as_deref(), Some(preview.as_str()));
        let env = resolved.env.expect("preview pins its environment");
        assert_eq!(env.id, seeded.id);
        assert_ne!(env.fleet_bucket, app.fleet_bucket);
        assert!(env.fleet_bucket.contains("envs/shop/feat"));
        // A sibling project is outside this grant's resource: 403, never a
        // scope oracle and never the sibling's data.
        let missing = resolve_scope(
            state,
            &access,
            &other.id,
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(missing, Err(ApiError::Forbidden(_))));
        // A target id owned by the sibling project reads as 404 too.
        let other_target =
            deployment_target::ensure_production_target(&harness.state.pool, &other.id)
                .await
                .expect("sibling target");
        let cross = resolve_scope(
            state,
            &access,
            &app.id,
            Some(other_target.id.as_str()),
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(cross, Err(ApiError::NotFound(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn target_grants_reach_only_their_own_target() {
        let (harness, app, production, preview) = harness_with_targets().await;
        let seeded = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead, Scope::ProjectDataWrite],
            authority::Resource::Target {
                project_id: app.id.clone(),
                target_id: preview.clone(),
            },
        )
        .await;
        let state = &harness.state;
        // Its own preview target resolves to the preview's own storage —
        // for reads and writes alike (stack spec §4.2).
        for (scope, action) in [
            (Scope::ProjectDataRead, "data.d1.read"),
            (Scope::ProjectDataWrite, "data.d1.query"),
        ] {
            let resolved = resolve_scope(
                state,
                &access,
                &app.id,
                Some(preview.as_str()),
                scope,
                action,
            )
            .await
            .expect("own target resolves");
            assert_eq!(resolved.target_id.as_deref(), Some(preview.as_str()));
            assert_eq!(resolved.env.expect("own target pins storage").id, seeded.id);
        }
        // The production default and the production row never reach the
        // sharing check: a target grant names neither, so the scope gate
        // fires first with a plain 403.
        for target in [None, Some(production.as_str())] {
            let denied = resolve_scope(
                state,
                &access,
                &app.id,
                target,
                Scope::ProjectDataRead,
                "data.d1.read",
            )
            .await;
            assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        }
        // … and naming another project is 403, not a scope oracle.
        let denied = resolve_scope(
            state,
            &access,
            "someone-else",
            Some(preview.as_str()),
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn scope_is_verified_before_existence() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            authority::Resource::Instance,
        )
        .await;
        // project:read is not project:data:read: 403 even for a real row.
        let denied = resolve_scope(
            &harness.state,
            &reader,
            &app.id,
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        // … and 403 for a project that does not exist, never a 404 oracle.
        let denied = resolve_scope(
            &harness.state,
            &reader,
            "missing-project",
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        // … while an instance grant carrying the scope reads a missing
        // project as 404: the gate passed, the row is simply absent.
        let instance = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Instance,
        )
        .await;
        let missing = resolve_scope(
            &harness.state,
            &instance,
            "missing-project",
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(missing, Err(ApiError::NotFound(_))));
        // Both instance-grant denials above audited: the gate only skips
        // rows for foreign or malformed addresses, never for its own.
        let denied: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE grant_id = ? AND outcome = 'denied'",
        )
        .bind(&reader.grant_id)
        .fetch_one(&harness.state.pool)
        .await
        .expect("audit count");
        assert_eq!(denied, 2);
        harness.finish().await;
    }

    #[tokio::test]
    async fn raw_queries_need_data_write() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // Every raw statement — even a plain SELECT — needs data:write:
        // Cello has no per-statement engine time limit, so a read-only
        // grant must never reach the executor. Refused before any backend
        // is touched (no cello in tests — the gate must fire first).
        for sql in ["SELECT * FROM orders", "DELETE FROM orders"] {
            let denied = d1_query(&harness.state, &reader, &app.id, None, "DB", sql, None).await;
            assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{sql}");
        }
        harness.finish().await;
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
    async fn mutation_audit_writes_attempted_then_terminal() {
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
        // A succeeding mutation records attempted then ok …
        let ok: Result<u64, ApiError> = run_mutation(
            &harness.state,
            &access,
            "data.d1.write",
            &app.id,
            "owner-test",
            None,
            || async { Ok(7u64) },
        )
        .await;
        assert_eq!(ok.unwrap(), 7);
        // … and a failing backend records attempted then failed.
        let failed: Result<u64, ApiError> = run_mutation(
            &harness.state,
            &access,
            "data.d1.write",
            &app.id,
            "owner-test",
            None,
            || async { Err::<u64, ApiError>(ApiError::internal("boom")) },
        )
        .await;
        assert!(matches!(failed, Err(ApiError::Internal(_))));
        let outcomes: Vec<String> =
            sqlx::query_scalar("SELECT outcome FROM audit_log WHERE grant_id = ? ORDER BY rowid")
                .bind(&access.grant_id)
                .fetch_all(&harness.state.pool)
                .await
                .expect("audit rows");
        assert_eq!(outcomes, vec!["attempted", "ok", "attempted", "failed"]);
        harness.finish().await;
    }

    #[tokio::test]
    async fn denied_scopes_write_denied_rows() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let denied = resolve_scope(
            &harness.state,
            &reader,
            &app.id,
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT action, outcome FROM audit_log WHERE grant_id = ?")
                .bind(&reader.grant_id)
                .fetch_all(&harness.state.pool)
                .await
                .expect("audit rows");
        assert_eq!(
            rows,
            vec![("data.d1.read".to_string(), "denied".to_string())]
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn denied_rows_skip_foreign_and_malformed_addresses() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // A well-formed but foreign project: refused, but no audit row
        // mints against another project's id.
        let foreign = crate::models::new_id();
        let denied = resolve_scope(
            &harness.state,
            &reader,
            &foreign,
            None,
            Scope::ProjectDataRead,
            "data.d1.read",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        // Malformed ids never audit either — neither a grant on this
        // project nor an instance grant may mint rows for them.
        for bad in ["!!!", &"x".repeat(200)] {
            let denied = resolve_scope(
                &harness.state,
                &reader,
                bad,
                None,
                Scope::ProjectDataRead,
                "data.d1.read",
            )
            .await;
            assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{bad:?}");
        }
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE grant_id = ?")
            .bind(&reader.grant_id)
            .fetch_one(&harness.state.pool)
            .await
            .expect("audit count");
        assert_eq!(count, 0, "foreign and malformed denials audit nothing");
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
    async fn mutation_lane_sheds_with_503() {
        let _serial = LANE_SERIAL.lock().await;
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let writer = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // Same shape as the transfer lane: per-owner share first, then
        // the global cap across owners.
        let mut held = Vec::new();
        for _ in 0..MUTATION_PER_OWNER {
            held.push(take_mutation_slot("owner-a").expect("share slot"));
        }
        let shed: Result<u64, ApiError> = run_mutation(
            &harness.state,
            &writer,
            "data.d1.write",
            &app.id,
            "owner-a",
            None,
            || async { Ok(1u64) },
        )
        .await;
        match shed {
            Err(ApiError::Busy { code, .. }) => assert_eq!(code, "mutation_busy"),
            other => panic!("expected 503 shed, got {other:?}"),
        }
        for project in ["q2", "q3", "q4"] {
            for _ in 0..MUTATION_PER_OWNER {
                held.push(take_mutation_slot(project).expect("global slot"));
            }
        }
        assert!(take_mutation_slot("q5").is_err(), "global lane sheds");
        drop(held);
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
        let child =
            exec::RawChildStream::spawn("sleep", &["30"], None, &[]).expect("spawn sleeper");
        let pid = child.pid().expect("child pid");
        let waiter = tokio::spawn(async move { child.finish().await });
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
        let (status, _) = waiter.await.expect("joined").expect("finish");
        assert!(!status.success(), "cleanup killed the sleeper");
    }

    #[tokio::test]
    async fn watchdog_frees_slot_and_kills_child_without_polling() {
        let _serial = LANE_SERIAL.lock().await;
        // A backend child that would sleep out the whole test: nothing ever
        // polls it, mirroring a client that stops reading mid-download.
        let child =
            exec::RawChildStream::spawn("sleep", &["30"], None, &[]).expect("spawn sleeper");
        let pid = child.pid().expect("child pid");
        let waiter = tokio::spawn(async move { child.finish().await });
        let guard = take_transfer_slot("owner-wd").expect("slot");
        let shared = Arc::new(std::sync::Mutex::new(Some(guard)));
        spawn_transfer_watchdog(shared.clone(), Some(pid), Duration::from_millis(100));
        // The stream is never polled; still, after the deadline the child
        // is dead (reaped here) and the slot is free again.
        let (status, _) = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("reaped after kill")
            .expect("waiter joined")
            .expect("finish");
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

    #[tokio::test]
    async fn mcp_query_shares_the_scope_gate() {
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let reader = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // The MCP tool runs the same shared callback: a mutating statement
        // on a read-only grant is refused before any backend is touched.
        let denied = mcp::d1_query(
            &harness.state,
            &reader,
            mcp::D1QueryArgs {
                project_id: app.id.clone(),
                database: "DB".into(),
                sql: "DELETE FROM orders".into(),
                target: None,
                max_rows: None,
            },
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        harness.finish().await;
    }

    #[tokio::test]
    async fn mcp_query_still_gates_foreign_targets() {
        let (harness, app, production, preview) = harness_with_targets().await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Target {
                project_id: app.id.clone(),
                target_id: preview.clone(),
            },
        )
        .await;
        // A target grant naming any other target is 403 before any backend
        // runs — no cello subprocess, no oracle.
        for target in [None, Some(production.clone())] {
            let denied = mcp::d1_query(
                &harness.state,
                &access,
                mcp::D1QueryArgs {
                    project_id: app.id.clone(),
                    database: "DB".into(),
                    sql: "SELECT * FROM orders".into(),
                    target,
                    max_rows: None,
                },
            )
            .await;
            assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        }
        harness.finish().await;
    }

    #[tokio::test]
    async fn every_data_mutation_writes_its_audit_row() {
        let (harness, app, production, _preview) = harness_with_targets().await;
        let access = grant_access(
            &harness.state.pool,
            &data_scopes(),
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // Exercise the audit helper the mutation paths share (the store calls
        // below would shell out to cello, so the helper is covered directly).
        for action in [
            "data.d1.write",
            "data.d1.delete_rows",
            "data.d1.query",
            "data.r2.put",
            "data.r2.delete",
        ] {
            audit_data(
                &harness.state.pool,
                &access,
                action,
                &app.id,
                Some(production.as_str()),
                "ok",
            )
            .await;
        }
        type AuditCheckRow = (String, Option<String>, Option<String>, String, String);
        let rows: Vec<AuditCheckRow> = sqlx::query_as(
            "SELECT action, project_id, target_id, scopes, outcome FROM audit_log WHERE grant_id = ? ORDER BY rowid",
        )
        .bind(&access.grant_id)
        .fetch_all(&harness.state.pool)
        .await
        .expect("audit rows");
        assert_eq!(rows.len(), 5);
        for (action, project_id, target_id, scopes, outcome) in &rows {
            assert_eq!(project_id.as_deref(), Some(app.id.as_str()));
            assert_eq!(target_id.as_deref(), Some(production.as_str()));
            assert_eq!(outcome, "ok");
            assert!(scopes.contains("project:data:read"));
            assert!(scopes.contains("project:data:write"));
            assert!(action.starts_with("data."));
        }
        harness.finish().await;
    }

    #[tokio::test]
    async fn preview_inventory_prefers_its_recorded_env_config() {
        // A preview's inventory resolves its own `environment.deployed_config`
        // (written by its last deploy), never production's.
        let (harness, app, _production, preview) = harness_with_targets().await;
        let env = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let prod = serde_json::json!({
            "d1_databases": [{"database_name": "PRODDB"}],
        });
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(prod.to_string())
            .bind(&app.id)
            .execute(&harness.state.pool)
            .await
            .expect("deployed config");
        crate::db::set_environment_deployed_config(
            &harness.state.pool,
            &env.id,
            Some(
                &serde_json::json!({
                    "d1_databases": [{"database_name": "PREVIEWDB"}],
                })
                .to_string(),
            ),
        )
        .await
        .expect("record preview config");
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let dbs = list_databases(&harness.state, &access, &app.id, Some(preview.as_str()))
            .await
            .expect("preview inventory reads its own config");
        assert_eq!(dbs.databases, vec!["PREVIEWDB".to_string()]);
        harness.finish().await;
    }

    #[tokio::test]
    async fn preview_without_a_record_falls_back_to_app_bindings() {
        // A preview deployed before config recording (F3) has no
        // `environment.deployed_config` yet: inventory falls back to the
        // app's deployed config instead of reading empty, until its next
        // deploy records the row.
        let (harness, app, _production, preview) = harness_with_targets().await;
        seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let wrangler = serde_json::json!({
            "d1_databases": [{"database_name": "PRODDB"}],
        });
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(wrangler.to_string())
            .bind(&app.id)
            .execute(&harness.state.pool)
            .await
            .expect("deployed config");
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let env =
            crate::db::get_environment_by_ref(&harness.state.pool, &app.id, "refs/heads/feat")
                .await
                .expect("env read")
                .expect("env row");
        assert!(
            env.deployed_config.is_none(),
            "no record without a preview deploy"
        );
        let dbs = list_databases(&harness.state, &access, &app.id, Some(preview.as_str()))
            .await
            .expect("preview inventory falls back");
        assert_eq!(dbs.databases, vec!["PRODDB".to_string()]);
        harness.finish().await;
    }

    #[tokio::test]
    async fn teardown_and_mutation_take_slug_then_env_in_the_same_order() {
        // B1: `Wal::lock` and `Wal::sync().lock` are the same per-slug mutex,
        // so slug-first everywhere is what keeps teardown and mutations from
        // deadlocking. The mutation side below follows the exact `svc::d1_*`
        // sequence (slug, then the env guard); the teardown side follows the
        // exact `guarded_teardown_row`-into-`teardown` sequence (slug guard,
        // then the env lock exclusive). A regression to env-first on either
        // side would hang here, and the timeouts turn that hang into a
        // failure — no wall-clock sleeps, only barriers.
        let (harness, app, _production, _preview) = harness_with_targets().await;
        let env = seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let slug = app.slug.clone();
        // The two spellings contend at all: holding one blocks the other.
        let held = harness.state.wal.lock(&slug).await;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                harness.state.wal.sync().lock(&slug)
            )
            .await
            .is_err(),
            "wal and sync locks must be the same mutex"
        );
        drop(held);
        // Teardown mid-wipe: the env lock held exclusive (the slug guard it
        // also holds is irrelevant here — nothing else runs yet).
        let write = crate::host::supervisor::env_mut_lock(&harness.state.procs, &env.id).await;
        let _held_write = write.write_owned().await;
        // The mutation side must pend on the env lock, never sail through:
        // that pending is what serializes it behind the wipe.
        let progress = std::sync::Arc::new(tokio::sync::Notify::new());
        let mutation = tokio::spawn({
            let state = harness.state.clone();
            let (app_id, slug, env_id) = (app.id.clone(), slug.clone(), env.id.clone());
            let progress = progress.clone();
            async move {
                let _sync = state.wal.sync().lock(&slug).await;
                let row = crate::db::get_environment(&state.pool, &env_id)
                    .await
                    .expect("row")
                    .expect("present");
                let _live = svc::live_env_guard(&state.procs, &state.pool, &app_id, Some(&row))
                    .await
                    .expect("guard");
                progress.notify_one();
            }
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), progress.notified())
                .await
                .is_err(),
            "mutation must wait for the teardown-held env lock"
        );
        // The wipe ends: the mutation side proceeds.
        drop(_held_write);
        tokio::time::timeout(std::time::Duration::from_secs(10), progress.notified())
            .await
            .expect("mutation side proceeds after the wipe");
        tokio::time::timeout(std::time::Duration::from_secs(10), mutation)
            .await
            .expect("mutation side joins")
            .expect("join");
        harness.finish().await;
    }

    #[tokio::test]
    async fn raw_query_refuses_a_preview_in_teardown() {
        // The guard refuses before any backend runs: a marked environment
        // never reaches `cello d1`.
        let (harness, app, _production, preview) = harness_with_targets().await;
        seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let env =
            crate::db::get_environment_by_ref(&harness.state.pool, &app.id, "refs/heads/feat")
                .await
                .expect("env read")
                .expect("env row");
        crate::host::supervisor::mark_env_teardown(&harness.state.procs, &env.id).await;
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataWrite],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let err = d1_query(
            &harness.state,
            &access,
            &app.id,
            Some(preview.as_str()),
            "maindb",
            "SELECT 1",
            None,
        )
        .await
        .expect_err("marked preview refuses");
        assert!(
            matches!(err, ApiError::NotFound(_)),
            "teardown refusal is a 404, got {err:?}"
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn inventory_lists_bindings_per_kind() {
        let (harness, app, production, preview) = harness_with_targets().await;
        seed_preview_env(
            &harness.state.pool,
            &harness.state.config,
            &app,
            "feat",
            "refs/heads/feat",
        )
        .await;
        let wrangler = serde_json::json!({
            "d1_databases": [{"database_name": "DB"}],
            "r2_buckets": [{"bucket_name": "files"}],
            "durable_objects": {"bindings": [{"class_name": "Counter", "name": "COUNTER"}]},
        });
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(wrangler.to_string())
            .bind(&app.id)
            .execute(&harness.state.pool)
            .await
            .expect("deployed config");
        let access = grant_access(
            &harness.state.pool,
            &[Scope::ProjectDataRead],
            authority::Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        // A project grant lists the production bindings …
        let dbs = list_databases(&harness.state, &access, &app.id, None)
            .await
            .expect("databases");
        assert_eq!(dbs.databases, vec!["DB".to_string()]);
        let buckets = r2_buckets(&harness.state, &access, &app.id, Some(production.as_str()))
            .await
            .expect("buckets");
        assert_eq!(buckets.buckets, vec!["files".to_string()]);
        let classes = do_classes(&harness.state, &access, &app.id, Some(production.as_str()))
            .await
            .expect("classes");
        assert_eq!(classes.classes, vec!["Counter".to_string()]);
        // … and naming a preview row lists the same binding names: the
        // inventory is config-level, while rows and objects resolve against
        // the preview's own storage.
        let preview_dbs = list_databases(&harness.state, &access, &app.id, Some(preview.as_str()))
            .await
            .expect("preview bindings");
        assert_eq!(preview_dbs.databases, vec!["DB".to_string()]);
        harness.finish().await;
    }

    /// The restore replay gate is the snapshot cap, not the 1 MiB statement
    /// cap: a 2 MiB dump passes a 32 MiB gate (the old `d1_exec` path
    /// refused it) while an over-cap dump still refuses — checked from
    /// metadata, never by buffering the file.
    #[test]
    fn restore_dump_gate_uses_the_snapshot_cap() {
        let dir = std::env::temp_dir();
        let small = dir.join(format!("noite-gate-small-{}.sql", crate::models::new_id()));
        let big = dir.join(format!("noite-gate-big-{}.sql", crate::models::new_id()));
        std::fs::write(&small, "SELECT 1;").expect("small dump");
        std::fs::write(&big, vec![b'x'; 2 * 1024 * 1024]).expect("big dump");
        // The old statement path refused anything past 1 MiB: this is the
        // wall the restore used to hit (BLOCKING 1).
        assert!(validate_sql_capped(&"x".repeat(2 * 1024 * 1024), D1_EXEC_MAX_SQL).is_err());
        // The file gate passes the same bytes under the snapshot cap …
        assert!(check_dump_size(&big, 32 * 1024 * 1024).is_ok());
        assert!(check_dump_size(&small, 32 * 1024 * 1024).is_ok());
        // … refuses past it, refuses empties, and refuses missing files.
        assert!(check_dump_size(&big, 1024 * 1024).is_err());
        std::fs::write(&small, "").expect("empty dump");
        assert!(check_dump_size(&small, 32 * 1024 * 1024).is_err());
        assert!(check_dump_size(&dir.join("noite-gate-missing.sql"), 32 * 1024 * 1024).is_err());
        let _ = std::fs::remove_file(&small);
        let _ = std::fs::remove_file(&big);
    }
}
