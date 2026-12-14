//! Operator transfer export (stack spec §7 per-app move).
//!
//! `POST /api/v1/projects/{id}/transfer/export` copies a project's portable state
//! from this instance's store to an operator-supplied S3 destination. It is
//! an instance-level operator operation (`instance:state`, or
//! `instance:admin`), so a project grant carrying the scope authorizes
//! nothing. Credentials come from `NOITE_TRANSFER_DEST_*`, never from the
//! request, the manifest, the audit row, or the OpenAPI document.
//!
//! Export set, and what is deliberately absent:
//! - `fleets/{slug}/cells/**`, `fleets/{slug}/r2/**` and the two portable KV
//!   large-value namespaces `fleets/{slug}/kv/blobs/**` and
//!   `fleets/{slug}/kv/blobs-v2/**`, each with every preserved header
//!   (`content-type`, the standard content headers and `x-amz-meta-*`)
//!   intact;
//! - a **blank** `own.json` per cell (`{"node":"","epoch":E}`), never the
//!   source owner record, with the source node/epoch recorded in the
//!   manifest;
//! - one `git bundle --all` of the project's mirror, with refs/tips recorded;
//! - `project.json` with the project head, state, effective limits, plaintext
//!   env values and sealed secret *names only* (sealed values are never
//!   exported; the destination must re-set them);
//! - `manifest.json` last, listing every object's size, SHA-256 and exact
//!   preserved headers, plus the bound fence id, cells/epochs, each D1
//!   declaration mapped to its portable Cello cell, git refs, exclusions and
//!   an explicit no-atomic-snapshot caveat: the fence blocks new writers, but
//!   a write admitted before it can land while objects are read.
//!
//! The export is admitted only under the exact fence id of a certified
//! (`quiesced`) migration fence for the same project. A `held` edge page is
//! not a fence; `quiescing`, `resuming` and `resumed` fences are refused.
//! Resume and export hold the same per-project lifecycle lock, so a resume
//! cannot release the fence while the copy is running.
//!
//! D1 state is the portable Cello cell bytes under `cells/__D1Database:*`;
//! there is no `cello d1 export` step. Each deployed declaration is mapped
//! from its canonical Cello identity (`database_id` when set, else
//! `database_name`, exactly `read_d1_project`) through the pinned Cello
//! 0.3.9 `d1_cell_scope` HMAC to that cell, so an importer can associate the
//! configured binding/display name with the bytes. A dump requires a
//! reachable fleet, and waking or keeping the fenced source live would defeat
//! the fence; the manifest requires integrity verification on a detached
//! restored copy at import, never at export.
//!
//! No wake data is copied: the destination re-seeds it from `cells/`.
//! Every copied object is written, read back, and verified; a size, hash or
//! metadata mismatch aborts with a typed 409 code. The operation is
//! idempotent by `(projectId, operationKey)` bound to the exact fence id: a
//! replay with the same body returns the stored receipt while that fence is
//! still quiesced, a different body is `idempotency_key_mismatch`. The
//! export runs in its own task, so a caller cancelling its request does not
//! abort the copy: it finishes and leaves the completed receipt for a replay.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::config::{canonical_transfer_endpoint, TransferDestination};
use crate::db;
use crate::db::fence as fence_db;
use crate::host::{exec, transfer};
use crate::models::App;
use crate::service;
use crate::AppState;

pub const CODE_IDEMPOTENCY_MISMATCH: &str = "idempotency_key_mismatch";
pub const CODE_IN_PROGRESS: &str = "transfer_in_progress";
pub const CODE_FAILED: &str = "transfer_failed";
pub const CODE_OWNER_MISSING: &str = "transfer_owner_record_missing";
pub const CODE_OWNER_INVALID: &str = "transfer_owner_record_invalid";
pub const CODE_FENCE_MISSING: &str = "transfer_fence_missing";
pub const CODE_FENCE_MISMATCH: &str = "transfer_fence_mismatch";
pub const CODE_FENCE_NOT_QUIESCED: &str = "transfer_fence_not_quiesced";
pub const CODE_RECEIPT_UNBOUND: &str = "transfer_receipt_unbound";
pub const CODE_KEY_TOO_LONG: &str = "transfer_key_too_long";
pub(crate) const MAX_FENCE_ID_BYTES: usize = 64;
/// S3 caps one object key at 1024 UTF-8 bytes (not characters).
pub(crate) const MAX_OBJECT_KEY_BYTES: usize = 1024;

pub(crate) const MAX_OPERATION_KEY_BYTES: usize = 128;

/// Test-only pause between fence validation and the first copy, so a router
/// test can hold an export open and prove a competing resume waits for it.
#[cfg(test)]
pub(crate) mod test_gate {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock};

    use tokio::sync::{Mutex, Notify};

    pub(crate) struct Gate {
        pub(crate) entered: Notify,
        pub(crate) release: Notify,
        /// Fired after the completed receipt is stored, so a test that
        /// dropped the caller can observe the detached task finishing
        /// without a wall-clock poll.
        pub(crate) completed: Notify,
    }

    static GATES: LazyLock<Mutex<HashMap<String, Arc<Gate>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(crate) async fn arm(app_id: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            entered: Notify::new(),
            release: Notify::new(),
            completed: Notify::new(),
        });
        GATES.lock().await.insert(app_id.to_string(), gate.clone());
        gate
    }

    pub(crate) async fn clear(app_id: &str) {
        GATES.lock().await.remove(app_id);
    }

    pub(crate) async fn fire(app_id: &str) -> Option<Arc<Gate>> {
        GATES.lock().await.get(app_id).cloned()
    }

    /// Signal a stored completed receipt to the armed gate, if any.
    pub(crate) async fn finished(app_id: &str) {
        if let Some(gate) = fire(app_id).await {
            gate.completed.notify_one();
        }
    }
}
pub(crate) const MANIFEST_FORMAT: &str = "noite-transfer-manifest-v1";
pub(crate) const PROJECT_FORMAT: &str = "noite-transfer-project-v1";
/// The spool lives on the runner's work volume, never the OS temp dir: a
/// D1 dump can be large and the container's `/tmp` is a small tmpfs.
const SPOOL_DIR: &str = "transfer";
/// Prefix for export spool directories under `SPOOL_DIR` so they never
/// collide with `transfer_import`'s `import-*` directories (even when an
/// app slug starts with `import-`).
const EXPORT_SPOOL_PREFIX: &str = "export-";
/// Export spool directories older than this have no live owner (matches the
/// import spool horizon and exceeds the 3600 s stale-claim lease).
const ORPHAN_EXPORT_SPOOL_SECS: u64 = 3600 + 300;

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
    /// The certified (`quiesced`) migration fence this copy is made under.
    /// It is bound into the idempotency hash, the receipt and the manifest.
    pub fence_id: String,
    pub destination: ExportDestination,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DestinationView {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CellView {
    pub cell: String,
    /// Source owner node (`""` for a released record).
    pub node: String,
    /// Source epoch: the destination writer starts at `epoch + 1`.
    pub epoch: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct D1View {
    /// Configured binding name (`binding`), when the deployed config declares
    /// one: what the app's code binds, which may differ from the display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
    /// Configured display name (`database_name`).
    pub database: String,
    /// Canonical Cello database identity: `database_id` when set, otherwise
    /// the display name, exactly as Cello 0.3.9 `read_d1_project` derives it.
    pub identity: String,
    /// Portable cell the database's bytes live at:
    /// `__D1Database:<hex>` from Cello's `d1_cell_scope(identity)`.
    pub cell: String,
    /// Destination key prefix holding this cell's objects:
    /// `{destinationPrefix}/{fleetPrefix}cells/{cell}`.
    pub key_prefix: String,
    /// Always `required_at_import`: no dump is produced from the fenced
    /// source. An importer restores a detached copy of the exported cell,
    /// then runs `cello d1 export` and `PRAGMA integrity_check` there.
    pub verification: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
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

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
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
    /// The exact certified fence the copy was made under.
    pub fence_id: String,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProjectHead {
    pub(crate) id: String,
    pub(crate) slug: String,
    pub(crate) name: String,
    pub(crate) subdomain: String,
    pub(crate) state: String,
    pub(crate) last_deploy_sha: Option<String>,
    pub(crate) updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EnvRecord {
    pub(crate) name: String,
    /// Empty for runner-provisioned rows: their value is a credential the
    /// destination must re-mint, never a plaintext export.
    pub(crate) value: String,
    pub(crate) updated_at: String,
    /// `""` (operator), `auth-default`, `void-proxy-token`, or
    /// `void-sandbox-admission`.
    pub(crate) source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProjectDoc {
    pub(crate) format: String,
    pub(crate) exported_at: String,
    pub(crate) project: ProjectHead,
    pub(crate) limits: service::limits::LimitsView,
    pub(crate) env: Vec<EnvRecord>,
    pub(crate) secrets: SecretsView,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SourceView {
    pub(crate) endpoint: String,
    pub(crate) bucket: String,
    pub(crate) fleet_prefix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ObjectEntry {
    /// `cell`, `r2`, `owner`, `project`, `git`, `kv-blob`, `kv-blob-v2`.
    pub(crate) kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_key: Option<String>,
    pub(crate) key: String,
    pub(crate) size: u64,
    pub(crate) sha256: String,
    /// Every preserved header, exactly as copied and verified: lower-case
    /// name to exact value (`content-type`, the standard content headers, and
    /// every `x-amz-meta-*`). This is `transfer::header_map` of the same
    /// `Fetched.headers` shape `verify` compares, not a second per-header
    /// field list that could drift from what was actually written.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WakeView {
    pub(crate) exported: bool,
}

/// What point-in-time claim the manifest does and does not make. The fence
/// blocks new writer admission, but it is a check, not a barrier: a write
/// admitted before the fence can complete while the copy is reading objects.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SnapshotView {
    /// Always false: the object set is fence-bound reads, not one atomic
    /// instant, so it never claims a consistent point-in-time snapshot.
    pub(crate) atomic: bool,
    /// What an importer must do about it.
    pub(crate) detail: String,
}

pub(crate) const SNAPSHOT_DETAIL: &str = "fence-bound object reads, not an atomic snapshot: a write admitted before the certified fence can land while the copy runs; re-verify the destination before cutover";

/// Every caveat a `noite-transfer-manifest-v1` artifact must state. The
/// exporter writes this list; the importer refuses a manifest that drops one,
/// so a hand-edited artifact cannot silently widen what was exported.
pub(crate) const EXCLUDED: &[&str] = &[
    "fleets/{slug}/wake/** (wake data is re-seeded from cells/)",
    "fleets/{slug}/cells/{cell}/own.json (source owner record; a blank record is written instead)",
    "fleets/{slug}/nodes/** (node leases are not tenant data)",
    "fleets/{slug}/kv/** outside kv/blobs/ and kv/blobs-v2/ (only the portable KV large-value namespaces are exported)",
    "deploy, runtime, telemetry and grant objects (never project data)",
    "cello d1 export dumps (D1 bytes ride in the cells/__D1Database:* cell objects; a detached restored copy is verified at import, never by waking the fenced source)",
    "sealed secret values (names are listed; the destination must re-set them)",
];

/// The fleet-wide D1 namespace key and reserved class name. Both are Cello
/// addresses, written out in Cello 0.3.9 (`engine_api::D1_NAMESPACE_KEY`,
/// `deploy::D1_CLASS`) rather than computed, and must stay byte-identical to
/// the pinned runtime.
const D1_NAMESPACE_KEY: &str = "cells:v1:d1:__D1Database";
const D1_CLASS: &str = "__D1Database";

/// One deployed D1 declaration reduced to structural identities: the binding
/// and display names, and the canonical identity the cell derives from. No
/// vars, ids beyond `database_id`, or credentials are copied.
#[derive(Debug, Clone, PartialEq, Eq)]
struct D1Declaration {
    binding: Option<String>,
    database: String,
    identity: String,
}

/// A `d1_databases` entry Cello's resolver refuses: `database_id` is present
/// but empty or not a string. It names the declaration, never the malformed
/// value, so an error can be logged or returned without echoing config text.
#[derive(Debug, PartialEq, Eq)]
struct InvalidD1Config {
    database: String,
}

/// The `d1_databases` declarations of a deployed wrangler config, in config
/// order, resolved exactly like Cello 0.3.9 `read_d1_project`: an entry whose
/// `database_name` is missing or not a string is skipped (an empty string is
/// not filtered here — Cello's deploy builder refuses it before a config can
/// be deployed, so a deployed config cannot hold one), identity is
/// `database_id` when absent or a non-empty string, and a present empty or
/// non-string `database_id` is a typed refusal, never a fallback to the
/// display name.
fn d1_declarations(config: &serde_json::Value) -> Result<Vec<D1Declaration>, InvalidD1Config> {
    let Some(entries) = config
        .get("d1_databases")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let mut declarations = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(database) = entry
            .get("database_name")
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        let binding = entry
            .get("binding")
            .and_then(serde_json::Value::as_str)
            .filter(|binding| !binding.is_empty())
            .map(str::to_string);
        let identity = match entry.get("database_id") {
            None => database.to_string(),
            Some(serde_json::Value::String(id)) if !id.is_empty() => id.clone(),
            Some(_) => {
                return Err(InvalidD1Config {
                    database: database.to_string(),
                });
            }
        };
        declarations.push(D1Declaration {
            binding,
            database: database.to_string(),
            identity,
        });
    }
    Ok(declarations)
}

/// Cello 0.3.9 `engine_api::d1_cell_scope`: the cell a D1 database's bytes
/// live at, derived from its canonical identity (never the binding name) by
/// two HMAC-SHA256 rounds in the fleet-wide namespace. Pinned by goldens in
/// this module's tests; a divergence here makes an import read an empty cell.
pub(crate) fn d1_cell_scope(database_identity: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};

    let key: [u8; 32] = Sha256::digest(D1_NAMESPACE_KEY.as_bytes()).into();
    let mut id = [0_u8; 32];
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key size");
    mac.update(database_identity.as_bytes());
    let first = mac.finalize().into_bytes();
    id[..16].copy_from_slice(&first.as_slice()[..16]);
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key size");
    mac.update(&id[..16]);
    let second = mac.finalize().into_bytes();
    id[16..].copy_from_slice(&second.as_slice()[..16]);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(64);
    for byte in id {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }
    format!("{D1_CLASS}:{hex}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Counts {
    pub(crate) objects: u64,
    pub(crate) bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Manifest {
    pub(crate) format: String,
    pub(crate) operation_key: String,
    pub(crate) fence_id: String,
    pub(crate) created_at: String,
    pub(crate) source: SourceView,
    pub(crate) destination: DestinationView,
    pub(crate) project: ProjectHead,
    pub(crate) objects: Vec<ObjectEntry>,
    pub(crate) cells: Vec<CellView>,
    pub(crate) d1: Vec<D1View>,
    pub(crate) git: GitView,
    pub(crate) wake: WakeView,
    pub(crate) snapshot: SnapshotView,
    pub(crate) secrets: SecretsView,
    pub(crate) counts: Counts,
    pub(crate) excluded: Vec<String>,
}

/// Typed failure inside the export body. Transport problems are `Internal`;
/// every data mismatch is a stable 409 code.
#[derive(Debug)]
enum Failure {
    Transfer(transfer::TransferError),
    OwnerMissing {
        cell: String,
    },
    OwnerInvalid {
        cell: String,
        detail: String,
    },
    /// A final destination object key exceeds S3's byte limit. Raised before
    /// the first PUT, so the destination prefix is still empty.
    DestinationKeyTooLong,
    /// A deployed D1 declaration whose `database_id` Cello's resolver
    /// refuses. Carries the display name only, never the malformed value.
    InvalidD1Config {
        database: String,
    },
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
            Self::DestinationKeyTooLong => ApiError::conflict_code(
                CODE_KEY_TOO_LONG,
                format!(
                    "an export object key exceeds S3's {MAX_OBJECT_KEY_BYTES}-byte limit; nothing was written"
                ),
            ),
            Self::InvalidD1Config { database } => {
                tracing::warn!(
                    database = %database,
                    "deployed D1 config has an invalid database_id; refusing the export"
                );
                ApiError::internal_fixed("the source D1 config is not exportable")
            }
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

pub(crate) fn idem_key(raw: &str) -> Result<String, ApiError> {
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

pub(crate) fn normalize_prefix(raw: Option<&str>) -> Result<String, ApiError> {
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

pub(crate) fn destination_key(prefix: &str, relative: &str) -> String {
    if prefix.is_empty() {
        relative.to_string()
    } else {
        format!("{prefix}/{relative}")
    }
}

/// S3 rejects a key over 1024 UTF-8 bytes. Every final key is checked
/// before the first PUT so a late, long key cannot leave the destination
/// prefix partially written and unusable for a fresh retry.
fn ensure_destination_key(key: &str) -> Result<(), Failure> {
    if key.len() > MAX_OBJECT_KEY_BYTES {
        return Err(Failure::DestinationKeyTooLong);
    }
    Ok(())
}

/// The project's bare mirror under the runner work volume. Shared by the
/// preflight (to know whether a git bundle key exists) and the bundler.
fn git_mirror(config: &crate::config::Config, app: &App) -> std::path::PathBuf {
    exec::work_root(config)
        .join("git-http")
        .join(format!("{}.git", app.slug))
}

fn normalized_destination(
    body: &ExportDestination,
    configured: &TransferDestination,
) -> Result<DestinationView, ApiError> {
    // The configured origin is the destination identity. Cosmetic request
    // spellings (scheme/host case, a trailing slash, a default port) resolve
    // to it; a path, query, fragment or userinfo is refused rather than
    // silently dropped, because the request text must never become an
    // alternate store. Every I/O, lock, receipt and hash below uses the
    // configured canonical string, not this request spelling.
    let endpoint = canonical_transfer_endpoint(&body.endpoint)
        .map_err(|detail| ApiError::bad(format!("destination endpoint {detail}")))?;
    let configured_endpoint = canonical_transfer_endpoint(&configured.endpoint).map_err(|_| {
        ApiError::internal_fixed("configured transfer destination is not an origin")
    })?;
    if endpoint != configured_endpoint {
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
        endpoint: configured_endpoint,
        bucket,
        prefix,
    })
}

fn body_hash(destination: &DestinationView, fence_id: &str) -> String {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Hashed<'a> {
        fence_id: &'a str,
        endpoint: &'a str,
        bucket: &'a str,
        prefix: &'a str,
    }
    let bytes = serde_json::to_vec(&Hashed {
        fence_id,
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

/// Runner-owned serialization scope for one destination store. Keying on the
/// endpoint and bucket, not the prefix, makes nested/overlapping prefixes
/// (e.g. `a` and `a/fleets`, which can address the same object) share one
/// lock. It covers exports in this process only; it is not a lock against
/// another writer touching the same bucket externally.
fn destination_lock_scope(destination: &DestinationView) -> String {
    format!("{}|{}", destination.endpoint, destination.bucket)
}

/// One process-wide lock per destination store, so two exports cannot
/// interleave writes at the same deterministic keys.
fn destination_lock(key: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::LazyLock<
        std::sync::Mutex<BTreeMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));
    let mut locks = LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks
        .entry(key.to_string())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// MCP/HTTP shared admission: one operator export. Returns the receipt; a
/// replay of a completed key returns the stored receipt unchanged.
///
/// The copy runs in its own task: dropping the caller's request (a
/// disconnected client, a cancelled future) detaches it instead of aborting
/// mid-copy, so the outcome is either a completed, replayable receipt or a
/// typed failure row, never a partial prefix with no authority.
pub async fn export(
    state: &AppState,
    access: &Access,
    project: &str,
    body: ExportBody,
) -> Result<ExportReceipt, ApiError> {
    let state = state.clone();
    let access = access.clone();
    let project = project.to_string();
    let handle = tokio::spawn(async move { export_inner(&state, &access, &project, body).await });
    match handle.await {
        Ok(result) => result,
        Err(error) => {
            tracing::warn!(error = %error, "transfer export task failed");
            Err(ApiError::internal_fixed(
                "runner could not complete the transfer",
            ))
        }
    }
}

/// The exact certified fence this export is made under, or a typed refusal.
/// A `held` edge page is not a fence: only the durable row's `quiesced`
/// state, after a certified drain, authorizes a migration copy.
async fn certified_fence(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    fence_id: &str,
) -> Result<fence_db::FenceRow, ApiError> {
    let row = fence_db::get(pool, app_id).await.map_err(internal)?;
    let Some(row) = row else {
        return Err(ApiError::conflict_code(
            CODE_FENCE_MISSING,
            "this project has no migration fence; quiesce it and export only a certified (quiesced) fence",
        ));
    };
    if row.fence_id != fence_id {
        return Err(ApiError::conflict_code(
            CODE_FENCE_MISMATCH,
            "fenceId does not match this project's migration fence; a refreshed or foreign fence cannot export",
        ));
    }
    if row.fence_state() != Some(fence_db::FenceState::Quiesced) {
        return Err(ApiError::conflict_code(
            CODE_FENCE_NOT_QUIESCED,
            format!(
                "fence {} is {}; only a certified quiesced fence can export",
                row.fence_id, row.state
            ),
        ));
    }
    Ok(row)
}

/// A stored receipt is the export's authority only when it names this project,
/// this operation key and the fence it was admitted under, with a manifest
/// hash to verify the destination against.
fn receipt_is_bound(receipt: &ExportReceipt, app_id: &str, key: &str, fence_id: &str) -> bool {
    receipt.project_id == app_id
        && receipt.operation_key == key
        && receipt.fence_id == fence_id
        && !receipt.manifest_key.is_empty()
        && !receipt.manifest_sha256.is_empty()
}

async fn export_inner(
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
    let fence_id = body.fence_id.trim().to_string();
    if fence_id.is_empty() || fence_id.len() > MAX_FENCE_ID_BYTES {
        return Err(ApiError::bad("fenceId must be 1..=64 chars"));
    }
    let destination = normalized_destination(&body.destination, configured)?;
    let key = idem_key(&body.operation_key)?;
    let hash = body_hash(&destination, &fence_id);
    let (source_bucket, _) = split_bucket_uri(&app.fleet_bucket).map_err(|f| f.into_api())?;
    if transfer::endpoint_matches(&state.config.s3_endpoint, &destination.endpoint)
        && destination.bucket == source_bucket
    {
        return Err(ApiError::bad(
            "destination must be a different store than the source; this export never writes to the source bucket",
        ));
    }

    // A resume holds this same lifecycle lock for its whole run, so the
    // fence the export validates cannot be released while bytes are copied.
    // A new quiesce cannot overwrite the live fence either (the fence begin
    // transaction returns the existing row); the post-copy re-read below is
    // the final check.
    let _lifecycle = service::project_lock::acquire(&app.id).await;
    let _fence = match certified_fence(&state.pool, &app.id, &fence_id).await {
        Ok(row) => row,
        Err(error) => {
            audit(&state.pool, access, &app.id, "denied").await;
            return Err(error);
        }
    };

    #[cfg(test)]
    if let Some(gate) = test_gate::fire(&app.id).await {
        gate.entered.notify_one();
        gate.release.notified().await;
    }

    let (claim_token, _destination_guard) =
        match claim(&state.pool, &app.id, &key, &access.principal_id, &hash).await? {
            Claim::Run(token) => {
                let guard = destination_lock(&destination_lock_scope(&destination))
                    .lock_owned()
                    .await;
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
                if !receipt_is_bound(&receipt, &app.id, &key, &fence_id) {
                    audit(&state.pool, access, &app.id, "denied").await;
                    return Err(ApiError::conflict_code(
                        CODE_RECEIPT_UNBOUND,
                        "the stored receipt is not bound to this project, operation key and fence",
                    ));
                }
                audit(&state.pool, access, &app.id, "ok").await;
                return Ok(*receipt);
            }
            Claim::Mismatch => {
                audit(&state.pool, access, &app.id, "denied").await;
                return Err(ApiError::conflict_code(
                    CODE_IDEMPOTENCY_MISMATCH,
                    "operationKey was already used for a different destination or fence",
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
    match run(state, &app, configured, &destination, &fence_id, &key).await {
        Ok(receipt) => {
            // The lifecycle lock excludes a resume, but re-read the row so a
            // fence that changed through any other path can never be reported
            // as the one this receipt is bound to.
            if certified_fence(&state.pool, &app.id, &fence_id)
                .await
                .is_err()
            {
                mark_failed(&state.pool, &app.id, &key, &claim_token).await;
                audit(&state.pool, access, &app.id, "failed").await;
                return Err(ApiError::conflict_code(
                    CODE_FENCE_NOT_QUIESCED,
                    "the fence stopped being certified while the export was running",
                ));
            }
            if let Err(error) = complete(&state.pool, &app.id, &key, &claim_token, &receipt).await {
                // Close the claim even when the receipt write failed: a
                // "running" row with no usable receipt blocks the key.
                mark_failed(&state.pool, &app.id, &key, &claim_token).await;
                audit(&state.pool, access, &app.id, "failed").await;
                return Err(error);
            }
            #[cfg(test)]
            test_gate::finished(&app.id).await;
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

/// Content type recorded for a source object that has none. Cello's LTX
/// store writes an object with only its `x-amz-meta-litestream-timestamp`,
/// so a headerless object is a real source shape, not a corrupt one: it is
/// copied and recorded as opaque bytes. Every object that does carry a
/// content type keeps it exactly.
const DEFAULT_CONTENT_TYPE: &str = "application/octet-stream";

/// Give a header set the export's content type when the source carries none,
/// keeping every other header untouched and the list sorted by name (the
/// `Fetched.headers` shape the manifest and read-back comparison use).
fn with_default_content_type(mut headers: Vec<(String, String)>) -> Vec<(String, String)> {
    if !headers.iter().any(|(name, _)| name == "content-type") {
        headers.push(("content-type".to_string(), DEFAULT_CONTENT_TYPE.to_string()));
        headers.sort_by(|a, b| a.0.cmp(&b.0));
    }
    headers
}

async fn copy_object(
    ctx: &CopyContext<'_>,
    source_key: &str,
    kind: &str,
) -> Result<ObjectEntry, Failure> {
    let dest_key = destination_key(ctx.prefix, source_key);
    let spool = transfer::spool_path(ctx.spool_dir, "object");
    let mut fetched =
        transfer::fetch_to_file(ctx.source, ctx.source_keys, source_key, &spool).await?;
    // The PUT, the destination read-back and the manifest entry all use this
    // one header set, so a defaulted content type is verified exactly like a
    // source one.
    fetched.headers = with_default_content_type(fetched.headers);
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
    Ok(ObjectEntry {
        kind: kind.to_string(),
        source_key: Some(source_key.to_string()),
        key: dest_key,
        size: fetched.size,
        sha256: fetched.sha256,
        headers: transfer::header_map(&fetched.headers),
    })
}

fn entry_from_fetched(
    kind: &str,
    source_key: Option<String>,
    key: String,
    fetched: &transfer::Fetched,
) -> ObjectEntry {
    ObjectEntry {
        kind: kind.to_string(),
        source_key,
        key,
        size: fetched.size,
        sha256: fetched.sha256.clone(),
        headers: transfer::header_map(&fetched.headers),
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

/// Remove orphaned export spool directories on runner boot before any HTTP
/// requests are admitted. Because no export can be in flight during boot,
/// every non-`import-*` spool directory under `<work_root>/transfer/` (both
/// `export-*` and any pre-prefix `<slug>-<id>` crash leftovers, which may
/// contain plaintext env in `project.json`) is reaped immediately.
pub async fn sweep_orphaned_spools_on_boot(config: &crate::config::Config) -> usize {
    let root = exec::work_root(config).join(SPOOL_DIR);
    sweep_export_spools_in(
        &root,
        std::time::SystemTime::now(),
        std::time::Duration::ZERO,
        true,
    )
    .await
}

/// Remove stale `export-*` spool directories older than
/// `ORPHAN_EXPORT_SPOOL_SECS` before starting a new export.
async fn sweep_stale_export_spools(config: &crate::config::Config) -> usize {
    let root = exec::work_root(config).join(SPOOL_DIR);
    sweep_export_spools_in(
        &root,
        std::time::SystemTime::now(),
        std::time::Duration::from_secs(ORPHAN_EXPORT_SPOOL_SECS),
        false,
    )
    .await
}

async fn sweep_export_spools_in(
    root: &std::path::Path,
    now: std::time::SystemTime,
    max_age: std::time::Duration,
    include_legacy_unprefixed: bool,
) -> usize {
    let Ok(mut entries) = tokio::fs::read_dir(root).await else {
        return 0;
    };
    let mut swept = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("import-") {
            continue;
        }
        if !include_legacy_unprefixed && !name.starts_with(EXPORT_SPOOL_PREFIX) {
            continue;
        }
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let expired = if max_age.is_zero() {
            true
        } else {
            metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > max_age)
        };
        if expired && tokio::fs::remove_dir_all(entry.path()).await.is_ok() {
            swept += 1;
        }
    }
    swept
}

async fn run(
    state: &AppState,
    app: &App,
    configured: &TransferDestination,
    destination: &DestinationView,
    fence_id: &str,
    operation_key: &str,
) -> Result<ExportReceipt, Failure> {
    let _ = sweep_stale_export_spools(&state.config).await;
    let spool_dir = exec::work_root(&state.config).join(SPOOL_DIR).join(format!(
        "{EXPORT_SPOOL_PREFIX}{}-{}",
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
        fence_id,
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
    fence_id: &str,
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
        destination.endpoint.clone(),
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

    // Plan the entire copy before the first PUT. Source inventories, owner
    // records and every final destination key are validated once here, so a
    // malformed owner or a key over S3's limit cannot leave a partial prefix
    // that a fresh retry would have to overwrite.
    struct PlannedCell {
        cell: String,
        node: String,
        epoch: u64,
        source_owner_key: String,
        data: Vec<transfer::Listed>,
    }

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
    let mut planned_cells: Vec<PlannedCell> = Vec::new();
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
        let data = cell_objects
            .into_iter()
            .filter(|object| object.key != own_key)
            .collect();
        planned_cells.push(PlannedCell {
            cell,
            node: owner.node,
            epoch: owner.epoch,
            source_owner_key: own_key,
            data,
        });
    }

    // R2 app objects: the fleet's reserved `r2/<bucket>/` tree.
    let r2_prefix = format!("{fleet_prefix}r2/");
    let mut r2_objects = transfer::list(&source_store, &source_keys, &r2_prefix).await?;
    r2_objects.sort_by(|a, b| a.key.cmp(&b.key));

    // KV large values: Cello 0.3.9 `BlobRef` keeps value bodies outside
    // `cells/`, under exactly two portable namespaces — `kv/blobs/`
    // (legacy bare-digest references, still readable) and `kv/blobs-v2/`
    // (epoch-scoped `e<epoch>/<digest>`). Copy both verbatim, like R2: no
    // other `kv/` subtree, wake data, node lease, deploy/runtime object or
    // grant is part of a project's portable state.
    let mut kv_inventories: Vec<(&'static str, Vec<transfer::Listed>)> = Vec::new();
    for (prefix, kind) in [("kv/blobs/", "kv-blob"), ("kv/blobs-v2/", "kv-blob-v2")] {
        let kv_prefix = format!("{fleet_prefix}{prefix}");
        let mut blobs = transfer::list(&source_store, &source_keys, &kv_prefix).await?;
        blobs.sort_by(|a, b| a.key.cmp(&b.key));
        kv_inventories.push((kind, blobs));
    }

    // Validate the bundle's destination even when the mirror has no HEAD
    // yet: an admitted Git writer can finish before the later bundle step.
    let git_key = destination_key(&destination.prefix, &format!("git/{}.bundle", app.slug));

    let project_key = destination_key(&destination.prefix, "project.json");
    let manifest_key = destination_key(&destination.prefix, "manifest.json");
    ensure_destination_key(&project_key)?;
    ensure_destination_key(&manifest_key)?;
    for planned in &planned_cells {
        for object in &planned.data {
            ensure_destination_key(&destination_key(&destination.prefix, &object.key))?;
        }
        ensure_destination_key(&destination_key(
            &destination.prefix,
            &format!("{fleet_prefix}cells/{}/own.json", planned.cell),
        ))?;
    }
    for object in &r2_objects {
        ensure_destination_key(&destination_key(&destination.prefix, &object.key))?;
    }
    for (_, blobs) in &kv_inventories {
        for object in blobs {
            ensure_destination_key(&destination_key(&destination.prefix, &object.key))?;
        }
    }
    ensure_destination_key(&git_key)?;

    // D1: one manifest entry per deployed declaration, mapped by canonical
    // identity to the portable Cello cell its bytes live at. The bytes are
    // the `cells/__D1Database:*` objects inventoried above; `cello d1 export`
    // needs a reachable fleet, and waking or keeping the fenced source live
    // would defeat the fence. The importer restores a detached copy of those
    // exact bytes and verifies it there. Validated before the first PUT so a
    // refused declaration cannot leave a partial prefix.
    let deployed = crate::host::storage::deployed_wrangler(&state.config, app)
        .await
        .map_err(Failure::Internal)?;
    let deployed = deployed.unwrap_or(serde_json::Value::Null);
    let mut d1: Vec<D1View> = d1_declarations(&deployed)
        .map_err(|error| Failure::InvalidD1Config {
            database: error.database,
        })?
        .into_iter()
        .map(|declaration| {
            let cell = d1_cell_scope(&declaration.identity);
            let key_prefix =
                destination_key(&destination.prefix, &format!("{fleet_prefix}cells/{cell}"));
            D1View {
                binding: declaration.binding,
                database: declaration.database,
                identity: declaration.identity,
                cell,
                key_prefix,
                verification: "required_at_import".into(),
            }
        })
        .collect();
    d1.sort_by(|a, b| a.database.cmp(&b.database).then(a.cell.cmp(&b.cell)));

    let mut objects: Vec<ObjectEntry> = Vec::new();
    let mut cells: Vec<CellView> = Vec::new();

    for planned in planned_cells {
        for object in &planned.data {
            // Keep the full source key (`fleets/{slug}/cells/...`) under the
            // operator prefix so an import sees the layout Cello expects.
            let entry = copy_object(&copy_ctx, &object.key, "cell").await?;
            objects.push(entry);
        }
        // A blank owner record, never the source's: the destination claims
        // its own node at `epoch + 1`, so the source node never round-trips.
        let blank = serde_json::to_vec(&serde_json::json!({
            "node": "",
            "epoch": planned.epoch,
        }))
        .unwrap_or_default();
        let dest_key = destination_key(
            &destination.prefix,
            &format!("{fleet_prefix}cells/{}/own.json", planned.cell),
        );
        let spool = transfer::spool_path(spool_dir, "blank-own.json");
        let headers = generated_headers("application/json", &[]);
        let fetched =
            transfer::put_bytes(&dest_store, &dest_keys, &dest_key, &blank, &headers, &spool)
                .await?;
        objects.push(entry_from_fetched(
            "owner",
            Some(planned.source_owner_key),
            dest_key,
            &fetched,
        ));
        cells.push(CellView {
            cell: planned.cell,
            node: planned.node,
            epoch: planned.epoch,
        });
    }
    cells.sort_by(|a, b| a.cell.cmp(&b.cell));

    for object in &r2_objects {
        let entry = copy_object(&copy_ctx, &object.key, "r2").await?;
        objects.push(entry);
    }
    for (kind, blobs) in kv_inventories {
        for object in &blobs {
            let entry = copy_object(&copy_ctx, &object.key, kind).await?;
            objects.push(entry);
        }
    }

    // Git: one bundle of every ref in the project's mirror.
    let (git, git_headers) =
        export_git(state, app, &dest_store, &dest_keys, git_key, spool_dir).await?;
    if let (Some(key), Some(size), Some(sha256)) = (git.key.clone(), git.size, git.sha256.clone()) {
        objects.push(ObjectEntry {
            kind: "git".into(),
            source_key: None,
            key,
            size,
            sha256,
            headers: transfer::header_map(&git_headers),
        });
    }

    // Project head, state, limits, plaintext env and sealed names only.
    let state_name = db::get_project_state(&state.pool, &app.id)
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    let limits = service::limits::get(state, &app.id)
        .await
        .map_err(|error| Failure::Internal(anyhow::anyhow!("{error}")))?;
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
        format: PROJECT_FORMAT.to_string(),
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
        format: MANIFEST_FORMAT.to_string(),
        operation_key: operation_key.to_string(),
        fence_id: fence_id.to_string(),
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
        snapshot: SnapshotView {
            atomic: false,
            detail: SNAPSHOT_DETAIL.to_string(),
        },
        secrets: secrets.clone(),
        counts: Counts {
            objects: objects_count,
            bytes: bytes_count,
        },
        excluded: EXCLUDED.iter().map(|caveat| caveat.to_string()).collect(),
    };
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|error| Failure::Internal(error.into()))?;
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
        fence_id: fence_id.to_string(),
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

async fn export_git(
    state: &AppState,
    app: &App,
    dest_store: &transfer::Store,
    dest_keys: &transfer::Keys,
    key: String,
    spool_dir: &std::path::Path,
) -> Result<(GitView, Vec<(String, String)>), Failure> {
    let bare = git_mirror(&state.config, app);
    if !bare.join("HEAD").exists() {
        return Ok((
            GitView {
                state: "empty".into(),
                key: None,
                head: None,
                refs: BTreeMap::new(),
                size: None,
                sha256: None,
            },
            Vec::new(),
        ));
    }
    let bundle = transfer::spool_path(spool_dir, "project.bundle");
    let (refs, head) = {
        let _guard = state.wal.sync().lock(&app.slug).await;
        let refs = git_refs(&bare).await?;
        if refs.is_empty() {
            return Ok((
                GitView {
                    state: "empty".into(),
                    key: None,
                    head: None,
                    refs,
                    size: None,
                    sha256: None,
                },
                Vec::new(),
            ));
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
    Ok((
        GitView {
            state: "exported".into(),
            key: Some(key),
            head,
            refs,
            size: Some(size),
            sha256: Some(sha256),
        },
        expected.headers,
    ))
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

    #[test]
    fn destination_prefix_normalizes_and_refuses_escapes() {
        assert_eq!(normalize_prefix(Some("/a//b/")).unwrap(), "a/b");
        assert!(normalize_prefix(Some("a/../b")).is_err());
        assert!(normalize_prefix(Some("a/./b")).is_err());
        assert_eq!(destination_key("x", "fleets/a"), "x/fleets/a");
        assert_eq!(destination_key("", "fleets/a"), "fleets/a");
    }

    #[test]
    fn only_a_missing_content_type_gets_the_octet_stream_default() {
        let pairs = |headers: &[(&str, &str)]| -> Vec<(String, String)> {
            headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        // The real headerless LTX shape gets the default and keeps its
        // metadata; the list stays sorted by name like `Fetched.headers`.
        assert_eq!(
            with_default_content_type(pairs(&[("x-amz-meta-litestream-timestamp", "t1")])),
            pairs(&[
                ("content-type", "application/octet-stream"),
                ("x-amz-meta-litestream-timestamp", "t1"),
            ])
        );
        // An object that carries a content type keeps it exactly.
        assert_eq!(
            with_default_content_type(pairs(&[
                ("x-amz-meta-cello-owner", "node"),
                ("content-type", "image/png"),
            ])),
            pairs(&[
                ("x-amz-meta-cello-owner", "node"),
                ("content-type", "image/png"),
            ])
        );
        assert_eq!(
            with_default_content_type(Vec::new()),
            vec![("content-type".to_string(), DEFAULT_CONTENT_TYPE.to_string())]
        );
    }

    fn configured(endpoint: &str) -> TransferDestination {
        TransferDestination {
            endpoint: endpoint.into(),
            access_key_id: "key".into(),
            secret_access_key: "secret".into(),
            session_token: None,
            region: "us-east-1".into(),
        }
    }

    fn destination(endpoint: &str, prefix: Option<&str>) -> ExportDestination {
        ExportDestination {
            endpoint: endpoint.into(),
            bucket: "bucket".into(),
            prefix: prefix.map(str::to_string),
        }
    }

    #[test]
    fn cosmetic_endpoint_variants_share_one_destination_identity() {
        let configured = configured("http://127.0.0.1:9000");
        let plain = normalized_destination(
            &destination("http://127.0.0.1:9000", Some("exports/shop")),
            &configured,
        )
        .unwrap();
        let cosmetic = normalized_destination(
            &destination("HTTP://127.0.0.1:9000/", Some("/exports//shop/")),
            &configured,
        )
        .unwrap();
        assert_eq!(
            (&plain.endpoint, &plain.bucket, &plain.prefix),
            (&cosmetic.endpoint, &cosmetic.bucket, &cosmetic.prefix)
        );
        assert_eq!(plain.endpoint, "http://127.0.0.1:9000");
        assert_eq!(body_hash(&plain, "fence"), body_hash(&cosmetic, "fence"));
        let plain_key = destination_lock_scope(&plain);
        let cosmetic_key = destination_lock_scope(&cosmetic);
        assert_eq!(plain_key, cosmetic_key);
        assert!(std::sync::Arc::ptr_eq(
            &destination_lock(&plain_key),
            &destination_lock(&cosmetic_key)
        ));

        // Nested/overlapping prefixes on one store share the same scope.
        let nested = normalized_destination(
            &destination("http://127.0.0.1:9000", Some("exports/shop/fleets")),
            &configured,
        )
        .unwrap();
        assert_eq!(destination_lock_scope(&nested), plain_key);
        let other_bucket = normalized_destination(
            &ExportDestination {
                endpoint: "http://127.0.0.1:9000".into(),
                bucket: "other".into(),
                prefix: None,
            },
            &configured,
        )
        .unwrap();
        assert_ne!(destination_lock_scope(&other_bucket), plain_key);
    }

    #[test]
    fn destination_endpoint_must_be_a_bare_origin() {
        let configured = configured("http://127.0.0.1:9000");
        for bad in [
            "http://127.0.0.1:9000/prefix",
            "http://127.0.0.1:9000/?query=1",
            "http://127.0.0.1:9000/#fragment",
            "http://user:pass@127.0.0.1:9000",
            "ftp://127.0.0.1:9000",
            "http://127.0.0.1:9001",
        ] {
            assert!(
                normalized_destination(&destination(bad, Some("exports/shop")), &configured)
                    .is_err(),
                "accepted {bad:?}"
            );
        }
    }

    #[test]
    fn destination_keys_are_preflighted_in_utf8_bytes() {
        assert!(ensure_destination_key(&"é".repeat(512)).is_ok());
        assert!(matches!(
            ensure_destination_key(&"é".repeat(513)),
            Err(Failure::DestinationKeyTooLong)
        ));
    }

    #[test]
    fn operation_key_is_trimmed_and_bounded() {
        assert_eq!(idem_key("  op-1 ").unwrap(), "op-1");
        assert!(idem_key("   ").is_err());
        assert!(idem_key(&"x".repeat(129)).is_err());
    }

    /// Goldens computed externally from the released Cello 0.3.9
    /// `engine_api::d1_cell_scope` (SHA-256 namespace key, two HMAC-SHA256
    /// rounds, lower-case hex), not from this implementation.
    #[test]
    fn d1_cell_scope_matches_released_cello_goldens() {
        assert_eq!(
            d1_cell_scope("orders"),
            "__D1Database:90ab46bbcb2db415216c967331ab44bcdd0dfe8677acbc3f41578110dce4f484"
        );
        assert_eq!(
            d1_cell_scope("shop-db"),
            "__D1Database:546ab179d0766231cddbdca6df511fc22f607070999fc659b5dec6f228c69fcf"
        );
        assert_eq!(
            d1_cell_scope("8f1c2d4a-9b3e-4f5a-9c7d-1e2f3a4b5c6d"),
            "__D1Database:d3c41d5b5d8aa5115c9fbe0cd8e5e5ef3dde4e925c0bf38587ea68e6523235e5"
        );
        // The binding name never changes the address.
        assert_ne!(d1_cell_scope("orders"), d1_cell_scope("ORDERS"));
    }

    #[test]
    fn d1_declarations_match_the_released_resolver() {
        let config = serde_json::json!({
            "d1_databases": [
                {"binding": "ORDERS", "database_name": "orders"},
                {
                    "binding": "CATALOG",
                    "database_name": "catalog",
                    "database_id": "8f1c2d4a-9b3e-4f5a-9c7d-1e2f3a4b5c6d"
                },
                {"binding": "MISSING_NAME"},
                {"binding": "NON_STRING_NAME", "database_name": 7},
                // Cello's resolver does not filter an empty display name; its
                // deploy builder refuses it, so a deployed config cannot hold
                // one, but the mapping mirrors the resolver rather than
                // inventing a skip.
                {"binding": "EMPTY_NAME", "database_name": ""},
            ]
        });
        assert_eq!(
            d1_declarations(&config).unwrap(),
            vec![
                D1Declaration {
                    binding: Some("ORDERS".into()),
                    database: "orders".into(),
                    identity: "orders".into(),
                },
                D1Declaration {
                    binding: Some("CATALOG".into()),
                    database: "catalog".into(),
                    identity: "8f1c2d4a-9b3e-4f5a-9c7d-1e2f3a4b5c6d".into(),
                },
                D1Declaration {
                    binding: Some("EMPTY_NAME".into()),
                    database: String::new(),
                    identity: String::new(),
                },
            ]
        );
        assert!(d1_declarations(&serde_json::json!({"vars": {}}))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn d1_declarations_refuse_an_invalid_database_id() {
        // Cello refuses a present empty or non-string `database_id`; it must
        // never fall back to the display name and address an unrelated cell.
        for id in [
            serde_json::json!(""),
            serde_json::json!(7),
            serde_json::Value::Null,
        ] {
            let config = serde_json::json!({
                "d1_databases": [{
                    "binding": "DB",
                    "database_name": "orders",
                    "database_id": id,
                }]
            });
            assert_eq!(
                d1_declarations(&config).unwrap_err(),
                InvalidD1Config {
                    database: "orders".into()
                }
            );
        }
        let failure = Failure::InvalidD1Config {
            database: "orders".into(),
        };
        assert!(matches!(
            failure.into_api(),
            ApiError::InternalFixed("the source D1 config is not exportable")
        ));
    }

    fn sample_receipt() -> ExportReceipt {
        ExportReceipt {
            operation_key: "k".into(),
            project_id: "p".into(),
            fence_id: "f".into(),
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

    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_work_dir() -> TempDirGuard {
        let dir = std::env::temp_dir().join(format!(
            "noite-export-spool-test-{}",
            crate::models::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDirGuard(dir)
    }

    #[tokio::test]
    async fn boot_sweep_reaps_orphaned_export_spools_and_preserves_imports() {
        let work = temp_work_dir();
        let transfer_root = work.0.join(SPOOL_DIR);
        let export_spool = transfer_root.join(format!("{EXPORT_SPOOL_PREFIX}shop-abc"));
        let legacy_spool = transfer_root.join("shop-legacy-123");
        let import_spool = transfer_root.join("import-dest-999");
        let sibling_dir = work.0.join("unrelated");
        for dir in [&export_spool, &legacy_spool, &import_spool, &sibling_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(export_spool.join("project.json"), r#"{"env":{"A":"1"}}"#).unwrap();
        std::fs::write(legacy_spool.join("project.json"), r#"{"env":{"B":"2"}}"#).unwrap();
        std::fs::write(import_spool.join("keep.txt"), "import").unwrap();
        std::fs::write(sibling_dir.join("keep.txt"), "sibling").unwrap();

        let swept = sweep_export_spools_in(
            &transfer_root,
            std::time::SystemTime::now(),
            std::time::Duration::ZERO,
            true,
        )
        .await;
        assert_eq!(swept, 2);
        assert!(!export_spool.exists(), "export spool must be reaped");
        assert!(!legacy_spool.exists(), "legacy export spool must be reaped");
        assert!(import_spool.exists(), "import spool must stay untouched");
        assert!(sibling_dir.exists(), "sibling dir must stay untouched");
    }

    #[tokio::test]
    async fn runtime_sweep_only_reaps_expired_export_spools() {
        let work = temp_work_dir();
        let transfer_root = work.0.join(SPOOL_DIR);
        let active = transfer_root.join(format!("{EXPORT_SPOOL_PREFIX}live-1"));
        let import_spool = transfer_root.join("import-1");
        std::fs::create_dir_all(&active).unwrap();
        std::fs::create_dir_all(&import_spool).unwrap();

        let max_age = std::time::Duration::from_secs(ORPHAN_EXPORT_SPOOL_SECS);
        let mtime = std::fs::metadata(&active).unwrap().modified().unwrap();

        // While younger than the horizon, an in-flight export spool stays intact.
        let young_now = mtime + std::time::Duration::from_secs(60);
        assert_eq!(
            sweep_export_spools_in(&transfer_root, young_now, max_age, false).await,
            0
        );
        assert!(active.exists());

        // Past the horizon, the orphaned export spool is removed; imports remain untouched.
        let expired_now = mtime + max_age + std::time::Duration::from_secs(10);
        assert_eq!(
            sweep_export_spools_in(&transfer_root, expired_now, max_age, false).await,
            1
        );
        assert!(!active.exists());
        assert!(import_spool.exists());
    }
}
