//! Operator transfer export (stack spec §7 per-app move).
//!
//! `POST /v2/projects/{id}/transfer/export` copies a project's portable state
//! from this instance's store to an operator-supplied S3 destination. It is
//! an instance-level operator operation (`instance:state`, or
//! `instance:admin`), so a project grant carrying the scope authorizes
//! nothing. Credentials come from `NOITE_TRANSFER_DEST_*`, never from the
//! request, the manifest, the audit row, or the OpenAPI document.
//!
//! Export set, and what is deliberately absent:
//! - `fleets/{slug}/cells/**` with `content-type` and `x-amz-meta-*` intact;
//! - a **blank** `own.json` per cell (`{"node":"","epoch":E}`), never the
//!   source owner record, with the source node/epoch recorded in the
//!   manifest;
//! - `fleets/{slug}/r2/**` app objects;
//! - one `cello d1 export` SQL dump per D1 database, replayed and
//!   `PRAGMA integrity_check`-ed before upload;
//! - one `git bundle --all` of the project's mirror, with refs/tips recorded;
//! - `project.json` with the project head, state, effective limits, plaintext
//!   env values and sealed secret *names only* (sealed values are never
//!   exported; the destination must re-set them);
//! - `manifest.json` last, listing every object's size, SHA-256, content type
//!   and `x-amz-meta-*`, plus cells/epochs, D1 dumps, git refs and exclusions.
//!
//! No wake data is copied: the destination re-seeds it from `cells/`.
//! Every copied object is written, read back, and verified; a size, hash,
//! metadata or D1 integrity mismatch aborts with a typed 409 code. The
//! operation is idempotent by `(projectId, operationKey)`: a replay with the
//! same body returns the stored receipt, a different body is
//! `idempotency_key_mismatch`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::Connection as _;
use utoipa::ToSchema;

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::config::TransferDestination;
use crate::db;
use crate::host::storage::TargetStore;
use crate::host::{exec, transfer};
use crate::models::App;
use crate::service;
use crate::AppState;

pub const CODE_IDEMPOTENCY_MISMATCH: &str = "idempotency_key_mismatch";
pub const CODE_IN_PROGRESS: &str = "transfer_in_progress";
pub const CODE_FAILED: &str = "transfer_failed";
pub const CODE_OWNER_MISSING: &str = "transfer_owner_record_missing";
pub const CODE_OWNER_INVALID: &str = "transfer_owner_record_invalid";
pub const CODE_INTEGRITY: &str = "transfer_integrity_failed";

const MAX_OPERATION_KEY_BYTES: usize = 128;
const MANIFEST_FORMAT: &str = "noite-transfer-manifest-v1";
const PROJECT_FORMAT: &str = "noite-transfer-project-v1";
/// The spool lives on the runner's work volume, never the OS temp dir: a
/// D1 dump can be large and the container's `/tmp` is a small tmpfs.
const SPOOL_DIR: &str = "transfer";

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExportDestination {
    /// Destination S3 endpoint. Must match `NOITE_TRANSFER_DEST_ENDPOINT`'s
    /// origin; credentials for it come from the runner's environment.
    pub endpoint: String,
    /// Destination bucket.
    pub bucket: String,
    /// Key prefix under the bucket; empty means the bucket root.
    #[serde(default)]
    pub prefix: Option<String>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExportBody {
    /// Stable operation identity (1..=128 bytes). A replay with the same key
    /// and body returns the stored receipt; a different body is a 409.
    pub operation_key: String,
    pub destination: ExportDestination,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DestinationView {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CellView {
    pub cell: String,
    /// Source owner node (`""` for a released record).
    pub node: String,
    /// Source epoch: the destination writer starts at `epoch + 1`.
    pub epoch: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct D1View {
    pub database: String,
    pub key: String,
    pub size: u64,
    pub sha256: String,
    pub integrity_check: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GitView {
    /// `exported` or `empty` (no mirror/refs to export).
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub refs: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SecretsView {
    /// Always false: sealed values never leave the instance.
    pub exported: bool,
    /// True: the destination must re-set every name below.
    pub reset_required: bool,
    pub names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExportReceipt {
    pub operation_key: String,
    pub project_id: String,
    pub destination: DestinationView,
    pub manifest_key: String,
    pub manifest_sha256: String,
    pub manifest_size: u64,
    /// Every exported object except the manifest itself.
    pub objects: u64,
    pub bytes: u64,
    pub cells: Vec<CellView>,
    pub d1: Vec<D1View>,
    pub git: GitView,
    pub secrets: SecretsView,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectHead {
    id: String,
    slug: String,
    name: String,
    subdomain: String,
    state: String,
    last_deploy_sha: Option<String>,
    updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct EnvRecord {
    name: String,
    /// Empty for runner-provisioned rows: their value is a credential the
    /// destination must re-mint, never a plaintext export.
    value: String,
    updated_at: String,
    /// `""` (operator), `auth-default`, `void-proxy-token`, or
    /// `void-sandbox-admission`.
    source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectDoc {
    format: &'static str,
    exported_at: String,
    project: ProjectHead,
    limits: serde_json::Value,
    env: Vec<EnvRecord>,
    secrets: SecretsView,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SourceView {
    endpoint: String,
    bucket: String,
    fleet_prefix: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ObjectEntry {
    /// `cell`, `r2`, `owner`, `project`, `d1`, `git`.
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_key: Option<String>,
    key: String,
    size: u64,
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct WakeView {
    exported: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Counts {
    objects: u64,
    bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    format: &'static str,
    operation_key: String,
    created_at: String,
    source: SourceView,
    destination: DestinationView,
    project: ProjectHead,
    objects: Vec<ObjectEntry>,
    cells: Vec<CellView>,
    d1: Vec<D1View>,
    git: GitView,
    wake: WakeView,
    secrets: SecretsView,
    counts: Counts,
    excluded: Vec<&'static str>,
}

/// Typed failure inside the export body. Transport problems are `Internal`;
/// every data mismatch is a stable 409 code.
#[derive(Debug)]
enum Failure {
    Transfer(transfer::TransferError),
    OwnerMissing { cell: String },
    OwnerInvalid { cell: String, detail: String },
    Integrity { database: String, detail: String },
    Internal(anyhow::Error),
}

impl From<transfer::TransferError> for Failure {
    fn from(error: transfer::TransferError) -> Self {
        Self::Transfer(error)
    }
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl Failure {
    fn into_api(self) -> ApiError {
        match self {
            Self::Transfer(error) => match &error {
                transfer::TransferError::Store { .. }
                | transfer::TransferError::Transport { .. }
                | transfer::TransferError::Spool { .. }
                | transfer::TransferError::Listing { .. } => {
                    tracing::warn!(code = error.code(), error = %error.message(), "transfer store failure");
                    ApiError::internal_fixed("transfer object store failed")
                }
                _ => ApiError::conflict_code(error.code(), error.message()),
            },
            Self::OwnerMissing { cell } => ApiError::conflict_code(
                CODE_OWNER_MISSING,
                format!(
                    "cell {cell} has data but no own.json owner record; cannot certify its epoch"
                ),
            ),
            Self::OwnerInvalid { cell, detail } => ApiError::conflict_code(
                CODE_OWNER_INVALID,
                format!("cell {cell} has an unreadable own.json owner record: {detail}"),
            ),
            Self::Integrity { database, detail } => ApiError::conflict_code(
                CODE_INTEGRITY,
                format!("D1 export for {database} failed integrity_check: {detail}"),
            ),
            Self::Internal(error) => {
                tracing::warn!(error = %format!("{error:#}"), "transfer export failed");
                ApiError::internal_fixed("runner could not complete the transfer")
            }
        }
    }
}

fn internal(error: sqlx::Error) -> ApiError {
    tracing::warn!(error = %format!("{error:#}"), "transfer datastore read failed");
    ApiError::internal("runner could not read the transfer state")
}

fn auditable_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Scope gate: `instance:state` on an instance-scoped grant (or
/// `instance:admin`). A project grant carrying `instance:state` authorizes
/// nothing, matching every other instance-only route. Denials audit only for
/// the grant's own project with a well-formed id.
async fn require_instance_state(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project: &str,
) -> Result<String, ApiError> {
    let project = project.trim();
    if access.allows(Scope::InstanceState, Some(project), None) {
        return Ok(project.to_string());
    }
    let own = match &access.resource {
        authority::Resource::Instance => true,
        authority::Resource::Project { project_id } => project_id == project,
        authority::Resource::Target { project_id, .. } => project_id == project,
    };
    if own && auditable_id(project) {
        audit(pool, access, project, "denied").await;
    }
    Err(ApiError::forbidden("grant does not allow this operation"))
}

async fn audit(pool: &sqlx::SqlitePool, access: &Access, project_id: &str, outcome: &str) {
    if let Err(error) = authority::write_audit(
        pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "transfer.export".to_string(),
            project_id: Some(project_id.to_string()),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(error = %format!("{error:#}"), "transfer audit append failed");
    }
}

fn idem_key(raw: &str) -> Result<String, ApiError> {
    let key = raw.trim();
    if key.is_empty() {
        return Err(ApiError::bad("operationKey is required"));
    }
    if key.len() > MAX_OPERATION_KEY_BYTES {
        return Err(ApiError::bad(format!(
            "operationKey is at most {MAX_OPERATION_KEY_BYTES} bytes"
        )));
    }
    Ok(key.to_string())
}

fn normalize_prefix(raw: Option<&str>) -> Result<String, ApiError> {
    let raw = raw.unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.chars().any(|c| c.is_control() || c == '\\') {
        return Err(ApiError::bad(
            "destination prefix contains a control character",
        ));
    }
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if parts
        .iter()
        .any(|segment| *segment == "." || *segment == "..")
    {
        return Err(ApiError::bad(
            "destination prefix must not contain `.` or `..` segments",
        ));
    }
    Ok(parts.join("/"))
}

fn destination_key(prefix: &str, relative: &str) -> String {
    if prefix.is_empty() {
        relative.to_string()
    } else {
        format!("{prefix}/{relative}")
    }
}

fn normalized_destination(
    body: &ExportDestination,
    configured: &TransferDestination,
) -> Result<DestinationView, ApiError> {
    let endpoint = body.endpoint.trim().trim_end_matches('/').to_string();
    if transfer::origin(&endpoint).is_none() {
        return Err(ApiError::bad(
            "destination endpoint must be an http(s) URL without userinfo, a query or a fragment",
        ));
    }
    if !transfer::endpoint_matches(&configured.endpoint, &endpoint) {
        return Err(ApiError::bad(
            "destination endpoint does not match the configured transfer destination",
        ));
    }
    let bucket = body.bucket.trim().to_string();
    if bucket.is_empty()
        || bucket.len() > 255
        || bucket.contains('/')
        || bucket.chars().any(char::is_control)
    {
        return Err(ApiError::bad(
            "destination bucket is not a valid bucket name",
        ));
    }
    let prefix = normalize_prefix(body.prefix.as_deref())?;
    Ok(DestinationView {
        endpoint,
        bucket,
        prefix,
    })
}

fn body_hash(destination: &DestinationView) -> String {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Hashed<'a> {
        endpoint: &'a str,
        bucket: &'a str,
        prefix: &'a str,
    }
    let bytes = serde_json::to_vec(&Hashed {
        endpoint: &destination.endpoint,
        bucket: &destination.bucket,
        prefix: &destination.prefix,
    })
    .unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

enum Claim {
    /// This caller owns the row for the returned claim token (`started_at`).
    Run(String),
    Replay(Box<ExportReceipt>),
    InProgress,
    Failed,
    Mismatch,
}

async fn claim(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    key: &str,
    principal_id: &str,
    hash: &str,
) -> Result<Claim, ApiError> {
    let token = crate::models::now_iso();
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO transfer_export \
         (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
         VALUES (?, ?, ?, ?, 'running', NULL, ?, NULL)",
    )
    .bind(project_id)
    .bind(key)
    .bind(principal_id)
    .bind(hash)
    .bind(&token)
    .execute(pool)
    .await
    .map_err(internal)?;
    if inserted.rows_affected() == 1 {
        return Ok(Claim::Run(token));
    }
    let row: Option<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT body_hash, status, receipt, started_at FROM transfer_export \
         WHERE project_id = ? AND operation_key = ?",
    )
    .bind(project_id)
    .bind(key)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    let Some((stored_hash, status, receipt, started_at)) = row else {
        return Err(ApiError::internal("transfer receipt vanished"));
    };
    if stored_hash != hash {
        return Ok(Claim::Mismatch);
    }
    match status.as_str() {
        "completed" => match receipt {
            Some(json) => serde_json::from_str::<ExportReceipt>(&json)
                .map(|receipt| Claim::Replay(Box::new(receipt)))
                .map_err(|error| {
                    tracing::warn!(error = %error, "stored transfer receipt is unreadable");
                    ApiError::internal_fixed("stored transfer receipt is unreadable")
                }),
            None => Err(ApiError::internal_fixed("stored transfer receipt is empty")),
        },
        "running" => {
            // A crashed runner (or a failed receipt write) must not block the
            // key forever. A running row older than the lease is reclaimed as
            // failed and the same key may retry; a live export finishes far
            // inside this window.
            const STALE_RUNNING_SECS: i64 = 3600;
            let stale = crate::models::parse_time(&started_at)
                .map(|started| {
                    chrono::Utc::now()
                        .signed_duration_since(started)
                        .num_seconds()
                        > STALE_RUNNING_SECS
                })
                .unwrap_or(false);
            if stale {
                // Reset atomically and only claim when this caller won the
                // compare-and-swap; a concurrent retry sees InProgress.
                let token = crate::models::now_iso();
                let reset = sqlx::query(
                    "UPDATE transfer_export SET status = 'running', started_at = ?, \
                     finished_at = NULL, receipt = NULL \
                     WHERE project_id = ? AND operation_key = ? AND status = 'running' \
                     AND started_at = ?",
                )
                .bind(&token)
                .bind(project_id)
                .bind(key)
                .bind(&started_at)
                .execute(pool)
                .await
                .map_err(internal)?;
                return Ok(if reset.rows_affected() == 1 {
                    Claim::Run(token)
                } else {
                    Claim::InProgress
                });
            }
            Ok(Claim::InProgress)
        }
        _ => Ok(Claim::Failed),
    }
}

async fn complete(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    key: &str,
    token: &str,
    receipt: &ExportReceipt,
) -> Result<(), ApiError> {
    let json = serde_json::to_string(receipt)
        .map_err(|_| ApiError::internal("transfer receipt is not serializable"))?;
    let done = sqlx::query(
        "UPDATE transfer_export SET status = 'completed', receipt = ?, finished_at = ? \
         WHERE project_id = ? AND operation_key = ? AND status = 'running' \
         AND started_at = ?",
    )
    .bind(json)
    .bind(crate::models::now_iso())
    .bind(project_id)
    .bind(key)
    .bind(token)
    .execute(pool)
    .await
    .map_err(internal)?;
    if done.rows_affected() != 1 {
        // A success must always leave a replayable receipt. Losing the claim
        // means another caller owns (or closed) the row; never answer 200.
        return Err(ApiError::conflict_code(
            "transfer_claim_lost",
            "the export finished after another caller reclaimed its claim; the destination may be partial, use a fresh operationKey and prefix",
        ));
    }
    Ok(())
}

/// Close the claim this caller owns. Token-fenced: an old caller can never
/// close a newer claim after a stale-lease reset.
async fn mark_failed(pool: &sqlx::SqlitePool, project_id: &str, key: &str, token: &str) {
    let _ = sqlx::query(
        "UPDATE transfer_export SET status = 'failed', finished_at = ? \
         WHERE project_id = ? AND operation_key = ? AND status = 'running' \
         AND started_at = ?",
    )
    .bind(crate::models::now_iso())
    .bind(project_id)
    .bind(key)
    .bind(token)
    .execute(pool)
    .await;
}

/// One process-wide lock per destination triple, so two exports cannot
/// interleave writes at the same deterministic keys.
fn destination_lock(key: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<BTreeMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks
        .entry(key.to_string())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// MCP/HTTP shared admission: one operator export. Returns the receipt; a
/// replay of a completed key returns the stored receipt unchanged.
pub async fn export(
    state: &AppState,
    access: &Access,
    project: &str,
    body: ExportBody,
) -> Result<ExportReceipt, ApiError> {
    let project = require_instance_state(&state.pool, access, project).await?;
    let app = db::get_app(&state.pool, &project)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("project not found"))?;
    let Some(configured) = state.config.transfer_destination.as_ref() else {
        return Err(ApiError::bad(
            "transfer destination is not configured; set NOITE_TRANSFER_DEST_*",
        ));
    };
    let destination = normalized_destination(&body.destination, configured)?;
    let key = idem_key(&body.operation_key)?;
    let hash = body_hash(&destination);
    let (source_bucket, _) = split_bucket_uri(&app.fleet_bucket).map_err(|f| f.into_api())?;
    if transfer::endpoint_matches(&state.config.s3_endpoint, &destination.endpoint)
        && destination.bucket == source_bucket
    {
        return Err(ApiError::bad(
            "destination must be a different store than the source; this export never writes to the source bucket",
        ));
    }
    let (claim_token, _destination_guard) = match claim(
        &state.pool,
        &app.id,
        &key,
        &access.principal_id,
        &hash,
    )
    .await?
    {
        Claim::Run(token) => {
            let state_name = match db::get_project_state(&state.pool, &app.id).await {
                Ok(state_name) => state_name,
                Err(error) => {
                    mark_failed(&state.pool, &app.id, &key, &token).await;
                    audit(&state.pool, access, &app.id, "failed").await;
                    return Err(internal(error));
                }
            };
            if state_name != "held" {
                mark_failed(&state.pool, &app.id, &key, &token).await;
                audit(&state.pool, access, &app.id, "denied").await;
                return Err(ApiError::conflict_code(
                    "transfer_source_not_held",
                    "hold the project (state `held`) before exporting; a live copy is not a point-in-time snapshot",
                ));
            }
            let lock_key = format!(
                "{}|{}|{}",
                destination.endpoint, destination.bucket, destination.prefix
            );
            let guard = destination_lock(&lock_key).lock_owned().await;
            let dest_store = transfer::Store::new(
                destination.endpoint.clone(),
                destination.bucket.clone(),
                configured.region.clone(),
            );
            let dest_keys = transfer::Keys {
                access_key_id: configured.access_key_id.clone(),
                secret_access_key: configured.secret_access_key.clone(),
                session_token: configured.session_token.clone(),
            };
            let list_prefix = if destination.prefix.is_empty() {
                String::new()
            } else {
                format!("{}/", destination.prefix)
            };
            let existing = match transfer::list(&dest_store, &dest_keys, &list_prefix).await {
                Ok(existing) => existing,
                Err(error) => {
                    mark_failed(&state.pool, &app.id, &key, &token).await;
                    audit(&state.pool, access, &app.id, "failed").await;
                    return Err(Failure::Transfer(error).into_api());
                }
            };
            if !existing.is_empty() {
                mark_failed(&state.pool, &app.id, &key, &token).await;
                audit(&state.pool, access, &app.id, "denied").await;
                return Err(ApiError::conflict_code(
                    "transfer_destination_not_empty",
                    "the destination prefix already holds objects; use a fresh prefix",
                ));
            }
            (token, Some(guard))
        }
        Claim::Replay(receipt) => {
            audit(&state.pool, access, &app.id, "ok").await;
            return Ok(*receipt);
        }
        Claim::Mismatch => {
            audit(&state.pool, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                CODE_IDEMPOTENCY_MISMATCH,
                "operationKey was already used for a different destination",
            ));
        }
        Claim::InProgress => {
            audit(&state.pool, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                CODE_IN_PROGRESS,
                "an export for this operationKey is still running",
            ));
        }
        Claim::Failed => {
            audit(&state.pool, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                CODE_FAILED,
                "a previous export for this operationKey failed; use a new operationKey",
            ));
        }
    };
    match run(state, &app, configured, &destination, &key).await {
        Ok(receipt) => {
            if let Err(error) = complete(&state.pool, &app.id, &key, &claim_token, &receipt).await {
                // Close the claim even when the receipt write failed: a
                // "running" row with no usable receipt blocks the key.
                mark_failed(&state.pool, &app.id, &key, &claim_token).await;
                audit(&state.pool, access, &app.id, "failed").await;
                return Err(error);
            }
            audit(&state.pool, access, &app.id, "ok").await;
            Ok(receipt)
        }
        Err(failure) => {
            mark_failed(&state.pool, &app.id, &key, &claim_token).await;
            audit(&state.pool, access, &app.id, "failed").await;
            Err(failure.into_api())
        }
    }
}

fn split_bucket_uri(uri: &str) -> Result<(String, String), Failure> {
    let rest = uri.strip_prefix("s3://").ok_or_else(|| {
        Failure::Internal(anyhow::anyhow!(
            "fleet bucket URI is not s3://bucket/prefix"
        ))
    })?;
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    let bucket = bucket.trim();
    let prefix = prefix.trim_matches('/');
    if bucket.is_empty() || prefix.is_empty() {
        return Err(Failure::Internal(anyhow::anyhow!(
            "fleet bucket URI names no bucket or prefix"
        )));
    }
    Ok((bucket.to_string(), prefix.to_string()))
}

/// One copied source object: read, upload with metadata, verify, record.
struct CopyContext<'a> {
    source: &'a transfer::Store,
    source_keys: &'a transfer::Keys,
    dest: &'a transfer::Store,
    dest_keys: &'a transfer::Keys,
    spool_dir: &'a std::path::Path,
    prefix: &'a str,
}

async fn copy_object(
    ctx: &CopyContext<'_>,
    source_key: &str,
    kind: &str,
) -> Result<ObjectEntry, Failure> {
    let dest_key = destination_key(ctx.prefix, source_key);
    let spool = transfer::spool_path(ctx.spool_dir, "object");
    let fetched = transfer::fetch_to_file(ctx.source, ctx.source_keys, source_key, &spool).await?;
    if !fetched
        .headers
        .iter()
        .any(|(name, _)| name == "content-type")
    {
        let _ = tokio::fs::remove_file(&spool).await;
        return Err(Failure::Transfer(
            transfer::TransferError::MetadataInvalid {
                key: source_key.to_string(),
                detail: "source object has no content-type".into(),
            },
        ));
    }
    transfer::put_file(
        ctx.dest,
        ctx.dest_keys,
        &dest_key,
        &spool,
        fetched.size,
        &fetched.headers,
    )
    .await?;
    transfer::verify(ctx.dest, ctx.dest_keys, &dest_key, &fetched).await?;
    let _ = tokio::fs::remove_file(&spool).await;
    let content_type = fetched
        .headers
        .iter()
        .find(|(name, _)| name == "content-type")
        .map(|(_, value)| value.clone());
    let metadata = fetched
        .headers
        .iter()
        .filter(|(name, _)| name.starts_with("x-amz-meta-"))
        .cloned()
        .collect();
    Ok(ObjectEntry {
        kind: kind.to_string(),
        source_key: Some(source_key.to_string()),
        key: dest_key,
        size: fetched.size,
        sha256: fetched.sha256,
        content_type,
        metadata,
    })
}

fn entry_from_fetched(
    kind: &str,
    source_key: Option<String>,
    key: String,
    fetched: &transfer::Fetched,
) -> ObjectEntry {
    let content_type = fetched
        .headers
        .iter()
        .find(|(name, _)| name == "content-type")
        .map(|(_, value)| value.clone());
    let metadata = fetched
        .headers
        .iter()
        .filter(|(name, _)| name.starts_with("x-amz-meta-"))
        .cloned()
        .collect();
    ObjectEntry {
        kind: kind.to_string(),
        source_key,
        key,
        size: fetched.size,
        sha256: fetched.sha256.clone(),
        content_type,
        metadata,
    }
}

fn generated_headers(content_type: &str, extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut headers = vec![("content-type".to_string(), content_type.to_string())];
    for (name, value) in extra {
        headers.push((name.to_string(), value.to_string()));
    }
    headers
}

/// Metadata values must be visible ASCII for a header; otherwise the fact
/// stays only in the manifest.
fn ascii_meta(value: &str) -> Option<String> {
    if !value.is_empty() && value.len() <= 1024 && value.bytes().all(|b| (0x20..=0x7e).contains(&b))
    {
        Some(value.to_string())
    } else {
        None
    }
}

async fn run(
    state: &AppState,
    app: &App,
    configured: &TransferDestination,
    destination: &DestinationView,
    operation_key: &str,
) -> Result<ExportReceipt, Failure> {
    let spool_dir = exec::work_root(&state.config).join(SPOOL_DIR).join(format!(
        "{}-{}",
        app.slug,
        crate::models::new_id()
    ));
    tokio::fs::create_dir_all(&spool_dir)
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    let result = run_inner(
        state,
        app,
        configured,
        destination,
        operation_key,
        &spool_dir,
    )
    .await;
    let _ = tokio::fs::remove_dir_all(&spool_dir).await;
    result
}

async fn run_inner(
    state: &AppState,
    app: &App,
    configured: &TransferDestination,
    destination: &DestinationView,
    operation_key: &str,
    spool_dir: &std::path::Path,
) -> Result<ExportReceipt, Failure> {
    let (source_bucket, fleet_prefix) = split_bucket_uri(&app.fleet_bucket)?;
    let fleet_prefix = format!("{fleet_prefix}/");
    let source_store = transfer::Store::new(
        state.config.s3_endpoint.clone(),
        source_bucket,
        state.config.aws_region.clone(),
    );
    let source_keys = transfer::Keys::runner(&state.config);
    let dest_store = transfer::Store::new(
        configured.endpoint.clone(),
        destination.bucket.clone(),
        configured.region.clone(),
    );
    let dest_keys = transfer::Keys {
        access_key_id: configured.access_key_id.clone(),
        secret_access_key: configured.secret_access_key.clone(),
        session_token: configured.session_token.clone(),
    };
    let copy_ctx = CopyContext {
        source: &source_store,
        source_keys: &source_keys,
        dest: &dest_store,
        dest_keys: &dest_keys,
        spool_dir,
        prefix: &destination.prefix,
    };

    let mut objects: Vec<ObjectEntry> = Vec::new();
    let mut cells: Vec<CellView> = Vec::new();

    // Cells: `fleets/{slug}/cells/**`, with blank owner records and epochs.
    let cells_prefix = format!("{fleet_prefix}cells/");
    let listed = transfer::list(&source_store, &source_keys, &cells_prefix).await?;
    let mut by_cell: BTreeMap<String, Vec<transfer::Listed>> = BTreeMap::new();
    for object in listed {
        let relative = object.key.strip_prefix(&cells_prefix).ok_or_else(|| {
            Failure::Internal(anyhow::anyhow!("listed key escaped the cells prefix"))
        })?;
        let Some((cell, rest)) = relative.split_once('/') else {
            return Err(Failure::OwnerInvalid {
                cell: relative.to_string(),
                detail: "object sits directly under cells/ instead of a cell directory".into(),
            });
        };
        if cell.is_empty() || rest.is_empty() {
            return Err(Failure::OwnerInvalid {
                cell: relative.to_string(),
                detail: "malformed cell key".into(),
            });
        }
        by_cell.entry(cell.to_string()).or_default().push(object);
    }
    for (cell, mut cell_objects) in by_cell {
        cell_objects.sort_by(|a, b| a.key.cmp(&b.key));
        let own_key = format!("{cells_prefix}{cell}/own.json");
        let own_spool = transfer::spool_path(spool_dir, "own.json");
        let owner = match transfer::fetch_to_file(&source_store, &source_keys, &own_key, &own_spool)
            .await
        {
            Ok(_) => {
                let bytes = tokio::fs::read(&own_spool)
                    .await
                    .map_err(|error| Failure::Internal(error.into()))?;
                let _ = tokio::fs::remove_file(&own_spool).await;
                #[derive(Deserialize)]
                struct OwnerWire {
                    #[serde(default)]
                    node: String,
                    epoch: u64,
                }
                match serde_json::from_slice::<OwnerWire>(&bytes) {
                    Ok(owner) => Some(owner),
                    Err(error) => {
                        return Err(Failure::OwnerInvalid {
                            cell: cell.clone(),
                            detail: error.to_string(),
                        });
                    }
                }
            }
            Err(transfer::TransferError::MissingSource { .. }) => None,
            Err(error) => return Err(error.into()),
        };
        let has_cell_data = cell_objects.iter().any(|object| object.key != own_key);
        let Some(owner) = owner else {
            if has_cell_data {
                return Err(Failure::OwnerMissing { cell });
            }
            // No owner record and no data: nothing portable to export.
            continue;
        };
        for object in &cell_objects {
            if object.key == own_key {
                continue;
            }
            // Keep the full source key (`fleets/{slug}/cells/...`) under the
            // operator prefix so an import sees the layout Cello expects.
            let entry = copy_object(&copy_ctx, &object.key, "cell").await?;
            objects.push(entry);
        }
        // A blank owner record, never the source's: the destination claims
        // its own node at `epoch + 1`, so the source node never round-trips.
        let blank = serde_json::to_vec(&serde_json::json!({
            "node": "",
            "epoch": owner.epoch,
        }))
        .unwrap_or_default();
        let relative = format!("cells/{cell}/own.json");
        let dest_key = destination_key(&destination.prefix, &format!("{fleet_prefix}{relative}"));
        let spool = transfer::spool_path(spool_dir, "blank-own.json");
        let headers = generated_headers("application/json", &[]);
        let fetched =
            transfer::put_bytes(&dest_store, &dest_keys, &dest_key, &blank, &headers, &spool)
                .await?;
        objects.push(entry_from_fetched(
            "owner",
            Some(own_key),
            dest_key,
            &fetched,
        ));
        cells.push(CellView {
            cell,
            node: owner.node,
            epoch: owner.epoch,
        });
    }
    cells.sort_by(|a, b| a.cell.cmp(&b.cell));

    // R2 app objects: the fleet's reserved `r2/<bucket>/` tree.
    let r2_prefix = format!("{fleet_prefix}r2/");
    let mut r2_objects = transfer::list(&source_store, &source_keys, &r2_prefix).await?;
    r2_objects.sort_by(|a, b| a.key.cmp(&b.key));
    for object in &r2_objects {
        let entry = copy_object(&copy_ctx, &object.key, "r2").await?;
        objects.push(entry);
    }

    // D1: logical export dumps, verified by replay + integrity_check.
    let d1 = export_d1(state, app, &dest_store, &dest_keys, destination, spool_dir).await?;
    for dump in &d1 {
        objects.push(ObjectEntry {
            kind: "d1".into(),
            source_key: None,
            key: dump.key.clone(),
            size: dump.size,
            sha256: dump.sha256.clone(),
            content_type: Some("application/sql".into()),
            metadata: BTreeMap::new(),
        });
    }

    // Git: one bundle of every ref in the project's mirror.
    let git = export_git(state, app, &dest_store, &dest_keys, destination, spool_dir).await?;
    if let (Some(key), Some(size), Some(sha256)) = (git.key.clone(), git.size, git.sha256.clone()) {
        objects.push(ObjectEntry {
            kind: "git".into(),
            source_key: None,
            key,
            size,
            sha256,
            content_type: Some("application/x-git-bundle".into()),
            metadata: BTreeMap::new(),
        });
    }

    // Project head, state, limits, plaintext env and sealed names only.
    let state_name = db::get_project_state(&state.pool, &app.id)
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    let limits = service::limits::get(state, &app.id)
        .await
        .map_err(|error| Failure::Internal(anyhow::anyhow!("{error}")))?;
    let limits = serde_json::to_value(&limits).map_err(|error| Failure::Internal(error.into()))?;
    let env_rows = db::list_env(&state.pool, &app.id)
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    let sealed = db::list_sealed_env(&state.pool, db::SecretOwner::App, &app.id)
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    let secret_names: Vec<String> = sealed.into_iter().map(|row| row.name).collect();
    let secrets = SecretsView {
        exported: false,
        reset_required: true,
        names: secret_names,
    };
    let project_head = ProjectHead {
        id: app.id.clone(),
        slug: app.slug.clone(),
        name: app.name.clone(),
        subdomain: app.subdomain.clone(),
        state: state_name,
        last_deploy_sha: app.last_deploy_sha.clone(),
        updated_at: app.updated_at.clone(),
    };
    let project_doc = ProjectDoc {
        format: PROJECT_FORMAT,
        exported_at: crate::models::now_iso(),
        project: project_head.clone(),
        limits,
        env: env_rows
            .into_iter()
            .map(|row| EnvRecord {
                name: row.name,
                value: if row.source.is_provisioned() {
                    String::new()
                } else {
                    row.value
                },
                updated_at: row.updated_at,
                source: row.source.as_str().to_string(),
            })
            .collect(),
        secrets: secrets.clone(),
    };
    let project_bytes =
        serde_json::to_vec_pretty(&project_doc).map_err(|error| Failure::Internal(error.into()))?;
    let project_key = destination_key(&destination.prefix, "project.json");
    let project_headers =
        generated_headers("application/json", &[("x-amz-meta-noite-kind", "project")]);
    let project_spool = transfer::spool_path(spool_dir, "project.json");
    let project_fetched = transfer::put_bytes(
        &dest_store,
        &dest_keys,
        &project_key,
        &project_bytes,
        &project_headers,
        &project_spool,
    )
    .await?;
    objects.push(entry_from_fetched(
        "project",
        None,
        project_key,
        &project_fetched,
    ));

    objects.sort_by(|a, b| a.key.cmp(&b.key));
    let objects_count = objects.len() as u64;
    let bytes_count = objects.iter().map(|object| object.size).sum();
    let manifest = Manifest {
        format: MANIFEST_FORMAT,
        operation_key: operation_key.to_string(),
        created_at: crate::models::now_iso(),
        source: SourceView {
            endpoint: state.config.s3_endpoint.clone(),
            bucket: source_store.bucket.clone(),
            fleet_prefix: fleet_prefix.clone(),
        },
        destination: destination.clone(),
        project: project_head,
        objects,
        cells: cells.clone(),
        d1: d1.clone(),
        git: git.clone(),
        wake: WakeView { exported: false },
        secrets: secrets.clone(),
        counts: Counts {
            objects: objects_count,
            bytes: bytes_count,
        },
        excluded: vec![
            "fleets/{slug}/wake/** (wake data is re-seeded from cells/)",
            "fleets/{slug}/cells/{cell}/own.json (source owner record; a blank record is written instead)",
            "fleets/{slug}/nodes/** (node leases are not tenant data)",
            "sealed secret values (names are listed; the destination must re-set them)",
        ],
    };
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|error| Failure::Internal(error.into()))?;
    let manifest_key = destination_key(&destination.prefix, "manifest.json");
    let manifest_headers =
        generated_headers("application/json", &[("x-amz-meta-noite-kind", "manifest")]);
    let manifest_spool = transfer::spool_path(spool_dir, "manifest.json");
    let manifest_fetched = transfer::put_bytes(
        &dest_store,
        &dest_keys,
        &manifest_key,
        &manifest_bytes,
        &manifest_headers,
        &manifest_spool,
    )
    .await?;

    Ok(ExportReceipt {
        operation_key: operation_key.to_string(),
        project_id: app.id.clone(),
        destination: destination.clone(),
        manifest_key,
        manifest_sha256: manifest_fetched.sha256,
        manifest_size: manifest_fetched.size,
        objects: objects_count,
        bytes: bytes_count,
        cells,
        d1,
        git,
        secrets,
    })
}

async fn export_d1(
    state: &AppState,
    app: &App,
    dest_store: &transfer::Store,
    dest_keys: &transfer::Keys,
    destination: &DestinationView,
    spool_dir: &std::path::Path,
) -> Result<Vec<D1View>, Failure> {
    let items = crate::host::storage::list_storage(&state.config, app, None)
        .await
        .map_err(Failure::Internal)?;
    let mut databases: BTreeSet<String> = BTreeSet::new();
    for item in items {
        if item.kind == "d1" {
            databases.insert(item.name);
        }
    }
    let mut out = Vec::new();
    for (index, database) in databases.into_iter().enumerate() {
        let dump = transfer::spool_path(spool_dir, &format!("d1-{index}.sql"));
        {
            let _guard = state.wal.sync().lock(&app.slug).await;
            crate::host::storage::d1_export_dump(
                &state.config,
                &state.pool,
                TargetStore { app, env: None },
                &database,
                &dump,
            )
            .await
            .map_err(Failure::Internal)?;
        }
        if let Err(error) = verify_sqlite_dump(&dump, spool_dir, index).await {
            let _ = tokio::fs::remove_file(&dump).await;
            return Err(Failure::Integrity {
                database,
                detail: error,
            });
        }
        let size = transfer::file_size(&dump).await?;
        let sha256 = transfer::sha256_file(&dump).await?;
        let safe = database
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>();
        let relative = format!("d1/{index}-{safe}.sql");
        let key = destination_key(&destination.prefix, &relative);
        let mut extra = vec![
            ("x-amz-meta-noite-kind", "d1-export"),
            ("x-amz-meta-noite-integrity-check", "ok"),
            ("x-amz-meta-noite-sha256", sha256.as_str()),
        ];
        let database_meta = ascii_meta(&database);
        if let Some(name) = database_meta.as_deref() {
            extra.push(("x-amz-meta-noite-database", name));
        }
        let headers = generated_headers("application/sql", &extra);
        transfer::put_file(dest_store, dest_keys, &key, &dump, size, &headers).await?;
        let expected = transfer::Fetched {
            size,
            sha256: sha256.clone(),
            headers,
        };
        transfer::verify(dest_store, dest_keys, &key, &expected).await?;
        let _ = tokio::fs::remove_file(&dump).await;
        out.push(D1View {
            database,
            key,
            size,
            sha256,
            integrity_check: "ok".into(),
        });
    }
    Ok(out)
}

/// Replay a `cello d1 export` SQL dump into a scratch SQLite database and
/// require `PRAGMA integrity_check` to answer exactly `ok`. There is no
/// single D1 file to PRAGMA, so the logical dump is the only verifiable
/// artifact.
async fn verify_sqlite_dump(
    dump: &std::path::Path,
    spool_dir: &std::path::Path,
    index: usize,
) -> Result<(), String> {
    let sql = tokio::fs::read_to_string(dump)
        .await
        .map_err(|error| format!("dump is unreadable: {error}"))?;
    let db_path = spool_dir.join(format!("integrity-{index}.sqlite"));
    let _ = tokio::fs::remove_file(&db_path).await;
    let options = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true);
    let mut connection = sqlx::SqliteConnection::connect_with(&options)
        .await
        .map_err(|error| format!("scratch database could not open: {error}"))?;
    let replay = async {
        if !sql.trim().is_empty() {
            // The dump is Cello's own `d1 export` output, not caller input:
            // replaying it into a scratch database is the integrity check.
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone()))
                .execute(&mut connection)
                .await
                .map_err(|error| format!("dump did not replay: {error}"))?;
        }
        let rows: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_all(&mut connection)
            .await
            .map_err(|error| format!("integrity_check did not run: {error}"))?;
        Ok::<(), String>(()).and_then(|_| {
            if rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok") {
                Ok(())
            } else {
                Err(format!("{rows:?}"))
            }
        })
    }
    .await;
    let _ = connection.close().await;
    let _ = tokio::fs::remove_file(&db_path).await;
    replay
}

async fn export_git(
    state: &AppState,
    app: &App,
    dest_store: &transfer::Store,
    dest_keys: &transfer::Keys,
    destination: &DestinationView,
    spool_dir: &std::path::Path,
) -> Result<GitView, Failure> {
    let bare = exec::work_root(&state.config)
        .join("git-http")
        .join(format!("{}.git", app.slug));
    if !bare.join("HEAD").exists() {
        return Ok(GitView {
            state: "empty".into(),
            key: None,
            head: None,
            refs: BTreeMap::new(),
            size: None,
            sha256: None,
        });
    }
    let bundle = transfer::spool_path(spool_dir, "project.bundle");
    let (refs, head) = {
        let _guard = state.wal.sync().lock(&app.slug).await;
        let refs = git_refs(&bare).await?;
        if refs.is_empty() {
            return Ok(GitView {
                state: "empty".into(),
                key: None,
                head: None,
                refs,
                size: None,
                sha256: None,
            });
        }
        let head = git_head(&bare).await?;
        let path = bundle.to_string_lossy().into_owned();
        let mut args = vec!["bundle", "create", path.as_str()];
        if head.is_some() {
            // `--all` alone excludes a detached HEAD; name it explicitly.
            args.push("HEAD");
        }
        args.push("--all");
        let output = exec::run_cmd_output(
            "git",
            &args,
            Some(&bare),
            &[],
            std::time::Duration::from_secs(300),
        )
        .await
        .map_err(Failure::Internal)?;
        if !output.status.success() {
            return Err(Failure::Internal(anyhow::anyhow!(
                "git bundle failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        (refs, head)
    };
    let size = transfer::file_size(&bundle).await?;
    let sha256 = transfer::sha256_file(&bundle).await?;
    let relative = format!("git/{}.bundle", app.slug);
    let key = destination_key(&destination.prefix, &relative);
    let mut extra = vec![
        ("x-amz-meta-noite-kind", "git-bundle"),
        ("x-amz-meta-noite-sha256", sha256.as_str()),
    ];
    let head_meta = ascii_meta(&head.clone().unwrap_or_default());
    if let Some(head) = head_meta.as_deref() {
        extra.push(("x-amz-meta-noite-head", head));
    }
    let headers = generated_headers("application/x-git-bundle", &extra);
    transfer::put_file(dest_store, dest_keys, &key, &bundle, size, &headers).await?;
    let expected = transfer::Fetched {
        size,
        sha256: sha256.clone(),
        headers,
    };
    transfer::verify(dest_store, dest_keys, &key, &expected).await?;
    let _ = tokio::fs::remove_file(&bundle).await;
    Ok(GitView {
        state: "exported".into(),
        key: Some(key),
        head,
        refs,
        size: Some(size),
        sha256: Some(sha256),
    })
}

async fn git_refs(bare: &std::path::Path) -> Result<BTreeMap<String, String>, Failure> {
    let output = exec::run_cmd_output(
        "git",
        &[
            "for-each-ref",
            "--format=%(refname)%1f%(objectname)",
            "refs/",
        ],
        Some(bare),
        &[],
        std::time::Duration::from_secs(60),
    )
    .await
    .map_err(Failure::Internal)?;
    if !output.status.success() {
        return Err(Failure::Internal(anyhow::anyhow!(
            "git for-each-ref failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut refs = BTreeMap::new();
    for line in text.lines() {
        if let Some((name, sha)) = line.split_once('\u{1f}') {
            if !name.is_empty() && !sha.is_empty() {
                refs.insert(name.to_string(), sha.to_string());
            }
        }
    }
    Ok(refs)
}

async fn git_head(bare: &std::path::Path) -> Result<Option<String>, Failure> {
    let output = exec::run_cmd_output(
        "git",
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        Some(bare),
        &[],
        std::time::Duration::from_secs(30),
    )
    .await
    .map_err(Failure::Internal)?;
    if !output.status.success() {
        return Ok(None);
    }
    let head = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok((!head.is_empty()).then_some(head))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spool() -> crate::testutil::TempDir {
        crate::testutil::TempDir::new("noite-transfer-integrity")
    }

    #[tokio::test]
    async fn valid_dump_replays_and_passes_integrity_check() {
        let dir = spool();
        let dump = dir.path().join("dump.sql");
        tokio::fs::write(
            &dump,
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT);\n\
             INSERT INTO items (name) VALUES ('a'), ('b');\n",
        )
        .await
        .unwrap();
        verify_sqlite_dump(&dump, dir.path(), 0).await.unwrap();
    }

    #[tokio::test]
    async fn malformed_dump_fails_integrity_check() {
        let dir = spool();
        let dump = dir.path().join("dump.sql");
        tokio::fs::write(&dump, "CREATE TABLE broken (id INTEGER;\n")
            .await
            .unwrap();
        let error = verify_sqlite_dump(&dump, dir.path(), 0).await.unwrap_err();
        assert!(error.contains("did not replay"), "{error}");
    }

    #[test]
    fn destination_prefix_normalizes_and_refuses_escapes() {
        assert_eq!(normalize_prefix(Some("/a//b/")).unwrap(), "a/b");
        assert!(normalize_prefix(Some("a/../b")).is_err());
        assert!(normalize_prefix(Some("a/./b")).is_err());
        assert_eq!(destination_key("x", "fleets/a"), "x/fleets/a");
        assert_eq!(destination_key("", "fleets/a"), "fleets/a");
    }

    #[test]
    fn operation_key_is_trimmed_and_bounded() {
        assert_eq!(idem_key("  op-1 ").unwrap(), "op-1");
        assert!(idem_key("   ").is_err());
        assert!(idem_key(&"x".repeat(129)).is_err());
    }

    fn sample_receipt() -> ExportReceipt {
        ExportReceipt {
            operation_key: "k".into(),
            project_id: "p".into(),
            destination: DestinationView {
                endpoint: "http://127.0.0.1:1".into(),
                bucket: "b".into(),
                prefix: "pre".into(),
            },
            manifest_key: "pre/manifest.json".into(),
            manifest_sha256: "00".into(),
            manifest_size: 0,
            objects: 0,
            bytes: 0,
            cells: Vec::new(),
            d1: Vec::new(),
            git: GitView {
                state: "empty".into(),
                key: None,
                head: None,
                refs: BTreeMap::new(),
                size: None,
                sha256: None,
            },
            secrets: SecretsView {
                exported: false,
                reset_required: true,
                names: Vec::new(),
            },
        }
    }

    #[tokio::test]
    async fn complete_requires_the_live_claim_and_stores_a_receipt() {
        let pool = crate::db::connect("sqlite::memory:").await.unwrap();
        let Claim::Run(token) = claim(&pool, "p", "k", "principal", "hash").await.unwrap() else {
            panic!("fresh claim");
        };
        complete(&pool, "p", "k", &token, &sample_receipt())
            .await
            .unwrap();
        let status: String = sqlx::query_scalar(
            "SELECT status FROM transfer_export WHERE project_id = 'p' AND operation_key = 'k'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "completed");
        // A second completion (claim already spent) is a hard error, never a
        // silent 200 with no receipt.
        let error = complete(&pool, "p", "k", &token, &sample_receipt())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ApiError::ConflictCode { ref code, .. } if code == "transfer_claim_lost"
        ));
    }

    #[tokio::test]
    async fn an_old_token_cannot_close_a_newer_claim() {
        let pool = crate::db::connect("sqlite::memory:").await.unwrap();
        let Claim::Run(_first) = claim(&pool, "p", "k", "principal", "hash").await.unwrap() else {
            panic!("fresh claim");
        };
        // The superseded caller's token is the backdated value itself, years
        // away from the reset token, so the fence is exercised deterministically.
        let aged = "2000-01-01T00:00:00.000Z";
        sqlx::query(
            "UPDATE transfer_export SET started_at = ? \
             WHERE project_id = 'p' AND operation_key = 'k'",
        )
        .bind(aged)
        .execute(&pool)
        .await
        .unwrap();
        let Claim::Run(new) = claim(&pool, "p", "k", "principal", "hash").await.unwrap() else {
            panic!("stale claim is reclaimed");
        };
        assert_ne!(aged, new);
        mark_failed(&pool, "p", "k", aged).await;
        let (status, started): (String, String) = sqlx::query_as(
            "SELECT status, started_at FROM transfer_export \
             WHERE project_id = 'p' AND operation_key = 'k'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "running", "old token must not close the new claim");
        assert_eq!(started, new);
        complete(&pool, "p", "k", &new, &sample_receipt())
            .await
            .unwrap();
    }
}
