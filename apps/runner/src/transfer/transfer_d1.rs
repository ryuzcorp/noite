//! Detached D1 verification for the phase-4 migration importer.
//!
//! The transfer **export** (`service::transfer`) copies a project's portable
//! cell bytes to an operator destination, but it never dumps D1: a dump needs
//! a reachable Cello fleet, and waking the fenced source would defeat the
//! fence. This module is the other half. It takes a validated D1 inventory
//! and the matching, already-verified `own.json`/LTX objects, restores a
//! detached copy into an operation-owned scratch store, runs a pinned Cello
//! 0.3.9 fleet over it, exports each database, and replays the dump into a
//! throwaway SQLite file for `PRAGMA integrity_check`.
//!
//! # Who may call it
//!
//! Only the durable importer, in-process. It is not an operator command and
//! has no HTTP route. The caller supplies every endpoint and credential:
//! the artifact store (where the verified objects live) and a dedicated
//! scratch store/prefix. Nothing here reads an endpoint, bucket, prefix or
//! credential from a manifest. In particular, the scratch prefix is derived
//! from the caller's base and the operation id, never from an object key.
//!
//! # What it touches
//!
//! - `cells/<cell>/own.json` and `cells/<cell>/ltx/**` for the **declared
//!   D1 cells only**, copied from the artifact store to
//!   `<scratch>/d1-verify/<op>/cells/...`. Other cells (Durable Objects,
//!   Workflows), wake data and everything else stay out of scratch.
//! - A generated inert Worker deployment (a handler that returns a string,
//!   `no_bundle`) carrying the same `d1_databases` declarations, so a normal
//!   bucket-backed Cello node has a deployment pointer to adopt. Imported
//!   Worker code and migrations never run.
//! - A fresh `CELLO_WATCH` state dir, loopback listeners, a fresh operator
//!   token, bucket durability and `--require-drain-proof`.
//!
//! # Settlement
//!
//! Success requires, in order: every materialized **physical cell** exported,
//! every dump replayed and exactly `ok` from `integrity_check`, an
//! authenticated **Preserve** shutdown certified by Cello's strict exit 0
//! (`service::fence::drain_certified`), and the exact operation-owned
//! resources removed (local work dir and scratch prefix). The scratch grant
//! must be dedicated and non-versioned; cleanup can prove current keys gone,
//! not version history. Any failure or
//! cancellation leaves a durable obligation: the importer must call
//! [`reap_obligation`] before retrying, and must never install the original
//! artifact on an unverified run. Scratch contents may mutate freely; the
//! destination installation reads only the original verified bytes.
//!
//! This checks **logical** recovery: the dump is Cello's own SQL export of
//! the restored cell. It is not a page-image check of the source artifact.

// The phase-4 importer is this module's consumer; the interface lands before
// that wiring so the migration slice can review the contract first.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::process::{Child, Command};

use crate::credentials::{mint_operator_token, OPERATOR_TOKEN_ENV};
use crate::deploy::fleet_env;
use crate::fleet::supervisor::{sigkill_tree, StopOutcome};
use crate::host::exec;
use crate::service::fence::drain_certified;
use crate::transfer::transfer;

/// Cello 0.3.9's logical dump cap (`storage::D1_MAX_EXPORT_BYTES`). The
/// export itself refuses past this; the verifier enforces it again on the
/// file the CLI wrote, so a corrupted or replaced file is also bounded.
pub(crate) const MAX_DUMP_BYTES: u64 = 32 * 1024 * 1024;
/// Total config entries, aliases included. Cello accepts several bindings
/// for one physical database, so this is separate from the distinct-cell cap.
/// The cap keeps a manifest from turning into thousands of subprocesses.
const MAX_DECLARATIONS: usize = 512;
/// Physical D1 cells restored/exported in one operation.
const MAX_DISTINCT_D1_CELLS: usize = 64;
/// One cell's object list: enough for any real LTX history, bounded so a
/// bad manifest cannot make the verifier list/copy forever.
const MAX_OBJECTS_PER_CELL: usize = 100_000;
/// Generous serialization/arg bound for the two upstream strings. This is not
/// a deployed-grammar cap: it only keeps a forged inventory from producing
/// multi-megabyte results or JSON, and sits far above any Cello deployment.
const MAX_DATABASE_BYTES: usize = 64 * 1024;
const MAX_IDENTITY_BYTES: usize = 64 * 1024;
/// A real owner record is a small JSON object. Bound the read before parsing
/// so a forged multi-gigabyte `own.json` cannot reach serde_json.
const MAX_OWNER_BYTES: usize = 4096;
/// A D1 cell above this size cannot produce Cello's 32 MiB logical dump; the
/// bound also keeps the scratch copy from turning a forged manifest into an
/// unbounded download. `u64` arithmetic saturates.
const MAX_CELL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Logical replay budget: a dump that cannot be applied in this window is
/// interrupted, not allowed to pin a runner thread forever.
const REPLAY_BUDGET: Duration = Duration::from_secs(120);
/// Scratch node stop fallback after its own `CELLO_SHUTDOWN_TOTAL_MS`.
const STOP_KILL_BUDGET: Duration = Duration::from_secs(5);
/// Cello's reserved rack-wide D1 namespace key and class, pinned to 0.3.9
/// (`engine_api::D1_NAMESPACE_KEY`, `deploy::D1_CLASS`). This is deliberately
/// recomputed here instead of trusting the manifest: the mapping
/// identity -> cell is part of what this verifier proves.
const D1_NAMESPACE_KEY: &str = "cells:v1:d1:__D1Database";
const D1_CLASS: &str = "__D1Database";
/// Reserved SQLite names the replay authorizer refuses: workerd's `_cf_`
/// reservation plus Cello's two LTX control tables. `sqlite_sequence` stays
/// writable because Cello's dump resets AUTOINCREMENT counters through it.
const RESERVED_TABLE_PREFIX: &str = "_cf_";
const LTX_CONTROL_TABLES: [&str; 2] = ["_litestream_seq", "_litestream_lock"];

/// One artifact object the importer already verified against `manifest.json`
/// (size, SHA-256 and preserved headers). The verifier rechecks all three
/// while copying; a mismatch aborts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedObject {
    /// Manifest kind: `owner` for `own.json`, `cell` for LTX.
    pub kind: String,
    pub key: String,
    pub size: u64,
    pub sha256: String,
    pub headers: BTreeMap<String, String>,
}

/// Where the verified export lives. `prefix` is the import operation's root
/// under the destination bucket; `fleet_prefix` is the copied fleet root
/// inside it (`fleets/<slug>/`), or empty when the caller laid `cells/` at the
/// artifact root. `objects` is the manifest's object list.
#[derive(Clone)]
pub(crate) struct ArtifactGrant {
    pub store: transfer::Store,
    pub keys: transfer::Keys,
    pub prefix: String,
    pub fleet_prefix: String,
    pub objects: Vec<VerifiedObject>,
}

/// Operation-owned scratch storage. The verifier appends
/// `d1-verify/<operation-id>` to `prefix`; the caller must never point this at
/// the artifact prefix (or a parent/child of it). Credentials are the
/// operation's own scoped grant, not the runner's root keys.
///
/// **Provisioning precondition:** the scratch bucket/prefix must be
/// dedicated and **non-versioned**. Cleanup deletes current keys and proves
/// the ListObjectsV2 result empty; a versioned bucket would keep the copied
/// `own.json`/LTX as versions behind delete markers and report success. The
/// importer must disable versioning and prove it (e.g. a signed `?versioning`
/// probe refusing `Enabled`/`Suspended`) when it provisions the grant.
#[derive(Clone)]
pub(crate) struct ScratchGrant {
    pub store: transfer::Store,
    pub keys: transfer::Keys,
    pub prefix: String,
}

/// Process limits and the pinned binary. The importer chooses these; every
/// subprocess and the node stop are bounded here, not by a caller timeout.
#[derive(Clone)]
pub(crate) struct ScratchRuntime {
    /// Pinned Cello 0.3.9 binary.
    pub cello_bin: String,
    /// Absolute, operation-writable root (the runner's work volume).
    pub work_root: PathBuf,
    /// Cello's own shutdown budget; the verifier waits this plus a margin
    /// before its SIGKILL fallback, exactly `StopGrace::for_quiesce`.
    pub stop_budget_ms: u64,
    pub startup_timeout: Duration,
    pub deploy_timeout: Duration,
    pub export_timeout: Duration,
}

impl ScratchRuntime {
    pub(crate) fn with_budget(
        cello_bin: impl Into<String>,
        work_root: impl Into<PathBuf>,
        stop_budget_ms: u64,
    ) -> Self {
        Self {
            cello_bin: cello_bin.into(),
            work_root: work_root.into(),
            stop_budget_ms,
            startup_timeout: Duration::from_secs(90),
            deploy_timeout: Duration::from_secs(120),
            export_timeout: Duration::from_secs(300),
        }
    }
}

/// One deployed `d1_databases` declaration reduced to structural identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeclaredD1 {
    pub binding: Option<String>,
    pub database: String,
    /// Cello's canonical identity: `database_id` when set, else the display
    /// name (`deploy::read_d1_project`).
    pub identity: String,
    /// Portable Cello cell: `__D1Database:<hex>`.
    pub cell: String,
}

/// A cell the export recorded as durable, with its source epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct D1CellState {
    pub cell: String,
    pub epoch: u64,
}

/// The manifest's D1 declaration list and cell/epoch view. A declaration
/// absent from `cells` is *declared but never materialized*; a declaration
/// present there but missing its owner object is *missing expected state*.
#[derive(Debug, Clone, Default)]
pub(crate) struct D1Inventory {
    pub declarations: Vec<DeclaredD1>,
    pub cells: Vec<D1CellState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum D1Outcome {
    /// The source declared the database but never claimed the cell: no
    /// owner record and no LTX. That is an empty database, not missing
    /// bytes, and the importer may create it at the destination.
    NeverMaterialized,
    /// Bytes were restored, exported and replayed under `integrity_check`.
    Verified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DumpReport {
    pub bytes: u64,
    pub sha256: String,
    pub tables: u64,
    pub rows: u64,
    /// Always `ok`; the field exists so the receipt is self-describing.
    pub integrity: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct D1Verification {
    pub binding: Option<String>,
    pub database: String,
    pub identity: String,
    pub cell: String,
    pub outcome: D1Outcome,
    pub dump: Option<DumpReport>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct D1VerificationSet {
    pub d1: Vec<D1Verification>,
    /// The exact prefix the operation owned and removed.
    pub scratch_prefix: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum D1VerifyError {
    #[error("invalid D1 verification input: {0}")]
    Invalid(String),
    #[error("D1 cell {cell} has no ownership record but the manifest records it as materialized")]
    MissingOwner { cell: String },
    #[error("D1 cell {cell} is missing expected state: {detail}")]
    MissingExpectedState { cell: String, detail: String },
    #[error("unexpected object {key} under D1 cell {cell}")]
    UnexpectedObject { cell: String, key: String },
    #[error("artifact object {key} failed verification: {detail}")]
    ObjectMismatch { key: String, detail: String },
    #[error("object store: {0}")]
    Transfer(#[from] transfer::TransferError),
    #[error("scratch deployment failed: {0}")]
    Deploy(String),
    #[error("scratch Cello node failed: {0}")]
    Node(String),
    #[error("D1 dump for {database} is {bytes} bytes, above the {limit}-byte cap")]
    DumpTooLarge {
        database: String,
        bytes: u64,
        limit: u64,
    },
    #[error("D1 dump for {database} cannot be replayed (unsupported): {detail}")]
    DumpUnsupported { database: String, detail: String },
    #[error("D1 dump for {database} is corrupt: {detail}")]
    DumpCorrupt { database: String, detail: String },
    #[error("D1 dump for {database} failed integrity_check: {detail}")]
    IntegrityFailed { database: String, detail: String },
    #[error("scratch node drain was not certified: {0}")]
    DrainUnproven(String),
    #[error("scratch cleanup failed: {0}")]
    Cleanup(String),
    #[error("scratch cleanup is still pending: {0}")]
    CleanupPending(String),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("internal: {0}")]
    Internal(String),
}

/// One verification request. `operation_id` is a path-safe, stable id the
/// importer derives for this migration attempt (for example a lowercase hash
/// of the export operation key). It is not the exporter's `operation_key`
/// verbatim: that key allows up to 128 arbitrary bytes, which is not a safe
/// path or scratch prefix.
pub(crate) struct VerifyD1Request {
    pub operation_id: String,
    pub artifact: ArtifactGrant,
    pub scratch: ScratchGrant,
    pub runtime: ScratchRuntime,
    pub inventory: D1Inventory,
}

/// Verify every declared D1 database against a detached scratch restore.
///
/// Returns only after a certified Preserve stop and successful cleanup. On
/// any `Err`, the importer must keep the operation unsettled and call
/// [`reap_obligation`] (same `operation_id`, scratch grant and work root)
/// before retrying. Scratch object contents may mutate; the destination
/// installation must still use only the original verified bytes.
pub(crate) async fn verify_detached(
    request: VerifyD1Request,
) -> Result<D1VerificationSet, D1VerifyError> {
    let VerifyD1Request {
        operation_id,
        artifact,
        scratch,
        runtime,
        inventory,
    } = request;
    validate_operation_id(&operation_id)?;
    // A retry with the same operation id is a fresh attempt: reap whatever a
    // cancelled or crashed run left (stray node, scratch prefix, work dir)
    // before copying anything. The importer must serialize one operation id.
    reap_obligation(&operation_id, &artifact, &scratch, &runtime.work_root).await?;
    let layout = Layout::new(&operation_id, &artifact, &scratch, &runtime)?;
    let plans = plan_cells(&artifact, &inventory)?;

    if plans
        .iter()
        .all(|p| matches!(p, CellPlan::NeverMaterialized(_)))
    {
        // Nothing to restore: no scratch node, no scratch objects. The
        // caller can settle the empty inventory directly.
        return Ok(D1VerificationSet {
            d1: plans
                .into_iter()
                .flat_map(|plan| match plan {
                    CellPlan::NeverMaterialized(declarations) => declarations
                        .into_iter()
                        .map(never_materialized)
                        .collect::<Vec<_>>(),
                    CellPlan::Verify(_) => Vec::new(),
                })
                .collect(),
            scratch_prefix: layout.scratch_prefix.clone(),
        });
    }

    // Every non-cancelled path runs cleanup before returning. A cancellation
    // drops the native child (`kill_on_drop`) but cannot run async cleanup;
    // the persisted obligation and the next `reap_obligation` cover it.
    let result = run_verification(&layout, &artifact, &scratch, &runtime, plans).await;
    let cleanup = reap_owned(&layout, &scratch).await;
    match (result, cleanup) {
        (Ok(mut set), Ok(())) => {
            set.scratch_prefix = layout.scratch_prefix.clone();
            Ok(set)
        }
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup_error)) => Err(D1VerifyError::Cleanup(format!(
            "{error}; additionally, cleanup failed: {cleanup_error}"
        ))),
    }
}

/// Reap a persisted abandoned operation using runner-side control keys
/// (never a child grant). The credential-free obligation is the only
/// authority: its operation id, scratch prefix, endpoint/bucket and work dir
/// must all match this operation and scratch base. With no obligation only an
/// empty derived prefix is accepted; a dirty prefix is refused, not deleted.
pub(crate) async fn reap_persisted_obligation(
    operation_id: &str,
    scratch: &ScratchGrant,
    work_root: &Path,
) -> Result<(), D1VerifyError> {
    validate_operation_id(operation_id)?;
    let scratch_base = normalize_prefix(&scratch.prefix, "scratch prefix", false)?;
    let derived = format!("{scratch_base}/d1-verify/{operation_id}");
    let work = work_root.join("d1-verify").join(operation_id);
    let obligation_path = work.join("obligation.json");
    let artifact_prefix = if obligation_path.exists() {
        let obligation: Obligation = serde_json::from_slice(
            &tokio::fs::read(&obligation_path)
                .await
                .map_err(D1VerifyError::Io)?,
        )
        .map_err(|_| {
            D1VerifyError::Cleanup(
                "persisted scratch obligation is unreadable; refusing to reap".into(),
            )
        })?;
        if obligation.operation_id != operation_id
            || obligation.scratch_prefix != derived
            || obligation.endpoint != scratch.store.endpoint
            || obligation.bucket != scratch.store.bucket
            || Path::new(&obligation.work_dir) != work
        {
            return Err(D1VerifyError::Cleanup(
                "persisted scratch obligation does not match this operation".into(),
            ));
        }
        obligation.artifact_prefix
    } else {
        let listed = transfer::list(&scratch.store, &scratch.keys, &format!("{derived}/")).await?;
        if !listed.is_empty() {
            return Err(D1VerifyError::Cleanup(format!(
                "scratch prefix {derived} holds objects with no obligation; refusing to delete them"
            )));
        }
        if work.exists() {
            remove_work_dir(work_root, &work, operation_id)?;
        }
        return Ok(());
    };
    // The artifact side is only used for overlap validation; the cleanup
    // itself deletes exactly the derived scratch prefix and work dir.
    let artifact = ArtifactGrant {
        store: scratch.store.clone(),
        keys: scratch.keys.clone(),
        prefix: artifact_prefix,
        fleet_prefix: String::new(),
        objects: Vec::new(),
    };
    reap_obligation(operation_id, &artifact, scratch, work_root).await
}

/// Reap what a crashed or cancelled run that established an obligation left
/// behind: its exact scratch prefix, its local work dir, and any scratch
/// Cello process still alive for that prefix. The persisted obligation is
/// validated against this grant first; a mismatch deletes nothing.
///
/// With **no** obligation, no scratch write can have happened (the base
/// obligation is written before `copy_cells`), so this only accepts an empty
/// derived prefix: a non-empty prefix is refused as stale/foreign rather than
/// deleted, and a leftover empty work dir is removed only if it is the exact
/// operation directory. A fresh call is therefore an empty-prefix probe.
///
/// A crash cannot certify a drain, so this path never settles an import: it
/// only prevents resource leaks. The importer must not treat a crash-reaped
/// run as verified.
pub(crate) async fn reap_obligation(
    operation_id: &str,
    artifact: &ArtifactGrant,
    scratch: &ScratchGrant,
    work_root: &Path,
) -> Result<(), D1VerifyError> {
    validate_operation_id(operation_id)?;
    let artifact_prefix = normalize_prefix(&artifact.prefix, "artifact prefix", true)?;
    let scratch_base = normalize_prefix(&scratch.prefix, "scratch prefix", false)?;
    ensure_no_overlap(&artifact_prefix, &scratch_base)?;
    if artifact_prefix.is_empty() && artifact.store.bucket == scratch.store.bucket {
        return Err(D1VerifyError::Invalid(
            "an empty artifact prefix cannot share a bucket with the scratch store".into(),
        ));
    }
    // F10 before any list/delete contact: a scratch endpoint carrying
    // userinfo is not a credential shape this operation accepts.
    bucket_for(&scratch.store, &scratch.keys)?;
    let scratch_prefix = format!("{scratch_base}/d1-verify/{operation_id}");
    let work = work_root.join("d1-verify").join(operation_id);
    // The persisted obligation is the authority that scratch writes
    // happened. It must describe exactly this operation and this caller's
    // store/prefix; a mismatch is a wrong-grant/wrong-operation reap and
    // deletes nothing.
    let obligation_path = work.join("obligation.json");
    let obligation: Option<Obligation> = if obligation_path.exists() {
        let obligation: Obligation = serde_json::from_slice(
            &tokio::fs::read(&obligation_path)
                .await
                .map_err(D1VerifyError::Io)?,
        )
        .map_err(|_| {
            D1VerifyError::Cleanup(
                "persisted scratch obligation is unreadable; refusing to reap".into(),
            )
        })?;
        if obligation.operation_id != operation_id
            || obligation.scratch_prefix != scratch_prefix
            || obligation.artifact_prefix != artifact_prefix
            || obligation.endpoint != scratch.store.endpoint
            || obligation.bucket != scratch.store.bucket
            || Path::new(&obligation.work_dir) != work
        {
            return Err(D1VerifyError::Cleanup(
                "persisted scratch obligation does not match this operation grant".into(),
            ));
        }
        Some(obligation)
    } else {
        None
    };
    // The sweep matches only this runner's own node tag (owning work dir +
    // op id): a sibling runner, or a concurrent test, sharing the pid
    // namespace and the scratch prefix keeps its nodes. The tag here must
    // equal the one the node started with, and `work` above is exactly the
    // `Layout::new` work dir the obligation check pins `work_dir` to.
    let node_tag = scratch_node_tag(&work, operation_id);
    let Some(obligation) = obligation else {
        // No obligation: there is no persisted token/pid to stop gracefully,
        // so the stray sweep runs before the empty-prefix probe.
        kill_stray_scratch_nodes(&node_tag).await;
        // No obligation means no scratch write happened (the base obligation
        // is written before `copy_cells`). A surviving object is stale or
        // foreign state this operation must not inherit; refuse rather than
        // delete it. An empty prefix is the only fresh-grant case.
        let listed =
            transfer::list(&scratch.store, &scratch.keys, &format!("{scratch_prefix}/")).await?;
        if !listed.is_empty() {
            return Err(D1VerifyError::Cleanup(format!(
                "scratch prefix {scratch_prefix} holds {} object(s) with no operation obligation; refusing to inherit stale state",
                listed.len()
            )));
        }
        if work.exists() {
            remove_work_dir(work_root, &work, operation_id)?;
        }
        return Ok(());
    };

    // Graceful first: a persisted pid/token may still answer an authenticated
    // Preserve stop. The cmdline sweep runs only after that attempt (and still
    // before any delete) so a group member cannot write during cleanup.
    if let Some(pid) = obligation.pid {
        if pid_is_scratch_node(pid, &node_tag) {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .map_err(|e| D1VerifyError::Internal(format!("preserve client: {e}")))?;
            let _ = client
                .post(format!(
                    "http://127.0.0.1:{}/shutdown?handoff=preserve",
                    obligation.internal
                ))
                .bearer_auth(&obligation.operator_token)
                .send()
                .await;
            wait_or_kill(pid, obligation.term_budget()).await;
        }
    }
    kill_stray_scratch_nodes(&node_tag).await;
    delete_scratch_prefix(&scratch.store, &scratch.keys, &scratch_prefix).await?;
    remove_work_dir(work_root, &work, operation_id)?;
    Ok(())
}

fn never_materialized(decl: DeclaredD1) -> D1Verification {
    D1Verification {
        binding: decl.binding,
        database: decl.database,
        identity: decl.identity,
        cell: decl.cell,
        outcome: D1Outcome::NeverMaterialized,
        dump: None,
    }
}

#[derive(Clone)]
struct Layout {
    operation_id: String,
    work_root: PathBuf,
    work: PathBuf,
    artifact_prefix: String,
    project: PathBuf,
    state: PathBuf,
    spool: PathBuf,
    scratch_prefix: String,
}

impl Layout {
    fn new(
        operation_id: &str,
        artifact: &ArtifactGrant,
        scratch: &ScratchGrant,
        runtime: &ScratchRuntime,
    ) -> Result<Self, D1VerifyError> {
        if !runtime.work_root.is_absolute() {
            return Err(D1VerifyError::Invalid(
                "the scratch work root must be absolute".into(),
            ));
        }
        if runtime.cello_bin.trim().is_empty() {
            return Err(D1VerifyError::Invalid("no Cello binary configured".into()));
        }
        let artifact_prefix = normalize_prefix(&artifact.prefix, "artifact prefix", true)?;
        normalize_fleet_prefix(&artifact.fleet_prefix)?;
        let scratch_base = normalize_prefix(&scratch.prefix, "scratch prefix", false)?;
        ensure_no_overlap(&artifact_prefix, &scratch_base)?;
        // An artifact at the bucket root shares every key with a same-store
        // scratch base. Refuse it: only per-object validation could draw the
        // boundary, and cleanup must never be able to hit a non-cell export
        // object (e.g. a tenant R2 key).
        if artifact_prefix.is_empty() && artifact.store.bucket == scratch.store.bucket {
            return Err(D1VerifyError::Invalid(
                "an empty artifact prefix cannot share a bucket with the scratch store".into(),
            ));
        }
        // Reject endpoint userinfo and malformed URLs before any credential
        // or subprocess reaches the store.
        bucket_for(&artifact.store, &artifact.keys)?;
        bucket_for(&scratch.store, &scratch.keys)?;
        let work = runtime.work_root.join("d1-verify").join(operation_id);
        let scratch_prefix = format!("{scratch_base}/d1-verify/{operation_id}");
        if scratch_prefix.len() > 1024 {
            return Err(D1VerifyError::Invalid("scratch prefix is too long".into()));
        }
        Ok(Self {
            operation_id: operation_id.to_string(),
            work_root: runtime.work_root.clone(),
            artifact_prefix,
            project: work.join("project"),
            state: work.join("state"),
            spool: work.join("spool"),
            work,
            scratch_prefix,
        })
    }
}

pub(crate) fn validate_operation_id(id: &str) -> Result<(), D1VerifyError> {
    let bytes = id.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || (!bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(D1VerifyError::Invalid(
            "operation id must be 1..=64 lowercase ASCII letters, digits or internal hyphens"
                .into(),
        ));
    }
    Ok(())
}

/// Normalize an S3 key prefix: no leading/trailing slash, no empty, `.` or
/// `..` segments, no control/whitespace/backslash. `allow_empty` is only for
/// an artifact that genuinely lives at the bucket root.
fn normalize_prefix(raw: &str, what: &str, allow_empty: bool) -> Result<String, D1VerifyError> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        if allow_empty {
            return Ok(String::new());
        }
        return Err(D1VerifyError::Invalid(format!("{what} is empty")));
    }
    if trimmed.len() > 512 || raw.starts_with('/') || raw.contains("//") {
        return Err(D1VerifyError::Invalid(format!("{what} is malformed")));
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(D1VerifyError::Invalid(format!(
                "{what} has an empty or traversal segment"
            )));
        }
    }
    if raw
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\' || c == '?' || c == '#')
    {
        return Err(D1VerifyError::Invalid(format!(
            "{what} has an unsupported character"
        )));
    }
    Ok(trimmed.to_string())
}

/// The fleet prefix always ends in `/` (or is empty for a root layout).
fn normalize_fleet_prefix(raw: &str) -> Result<String, D1VerifyError> {
    if raw.is_empty() {
        return Ok(String::new());
    }
    let trimmed = raw.trim_end_matches('/');
    let normalized = normalize_prefix(trimmed, "fleet prefix", false)?;
    Ok(format!("{normalized}/"))
}

/// Scratch and artifact prefixes must not contain each other: cleanup deletes
/// the scratch prefix, and a nested or equal artifact would lose verified
/// bytes. Empty artifact prefixes are allowed; the per-object key check later
/// still refuses a scratch prefix that swallows an artifact object.
fn ensure_no_overlap(artifact: &str, scratch: &str) -> Result<(), D1VerifyError> {
    let in_scratch = !artifact.is_empty()
        && (scratch == artifact
            || scratch.starts_with(&format!("{artifact}/"))
            || artifact.starts_with(&format!("{scratch}/")));
    if in_scratch {
        return Err(D1VerifyError::Invalid(
            "scratch prefix overlaps the artifact prefix".into(),
        ));
    }
    if scratch.is_empty() {
        return Err(D1VerifyError::Invalid("scratch prefix is empty".into()));
    }
    Ok(())
}

#[derive(Debug)]
enum CellPlan {
    NeverMaterialized(Vec<DeclaredD1>),
    Verify(Box<PlannedCell>),
}

/// One physical cell verified once, with every declaration that maps to it
/// retained. Cello accepts several bindings/display names sharing one
/// `database_id`; the exporter emits one declaration per config entry, so
/// they must be grouped, not rejected.
#[derive(Debug)]
struct PlannedCell {
    cell: String,
    identity: String,
    declarations: Vec<DeclaredD1>,
    epoch: u64,
    owner: PlannedObject,
    ltx: Vec<PlannedObject>,
    /// Scratch-local names: the source names are never reused in the inert
    /// deployment, so upstream-valid lengths/charsets cannot be narrowed.
    scratch_binding: String,
    scratch_database: String,
}

#[derive(Debug)]
struct PlannedObject {
    object: VerifiedObject,
    /// Exact key relative to the cell root, carried into the scratch copy so
    /// the layout is preserved rather than reconstructed.
    relative: String,
}

fn plan_cells(
    artifact: &ArtifactGrant,
    inventory: &D1Inventory,
) -> Result<Vec<CellPlan>, D1VerifyError> {
    if inventory.declarations.len() > MAX_DECLARATIONS {
        return Err(D1VerifyError::Invalid(format!(
            "{} D1 declarations exceeds the {MAX_DECLARATIONS} cap",
            inventory.declarations.len()
        )));
    }
    // Duplicate manifest object keys are never honest; check once so no
    // later selection can pick one of two conflicting digests.
    let mut keys = BTreeSet::new();
    for object in &artifact.objects {
        validate_object_key(&object.key)?;
        if !keys.insert(object.key.as_str()) {
            return Err(D1VerifyError::Invalid(format!(
                "duplicate artifact object {}",
                object.key
            )));
        }
    }

    // Group declarations by physical cell. Aliases of one `database_id` are
    // valid; only a conflicting identity for one cell is a real conflict.
    struct Group {
        cell: String,
        identity: String,
        declarations: Vec<DeclaredD1>,
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut by_cell: HashMap<String, usize> = HashMap::new();
    for decl in &inventory.declarations {
        validate_declaration(decl)?;
        match by_cell.get(&decl.cell).copied() {
            None => {
                by_cell.insert(decl.cell.clone(), groups.len());
                groups.push(Group {
                    cell: decl.cell.clone(),
                    identity: decl.identity.clone(),
                    declarations: vec![decl.clone()],
                });
            }
            Some(index) => {
                if groups[index].identity != decl.identity {
                    return Err(D1VerifyError::Invalid(format!(
                        "D1 cell {} is declared with conflicting identities {:?} and {:?}",
                        decl.cell, groups[index].identity, decl.identity
                    )));
                }
                groups[index].declarations.push(decl.clone());
            }
        }
    }
    if groups.len() > MAX_DISTINCT_D1_CELLS {
        return Err(D1VerifyError::Invalid(format!(
            "{} distinct D1 cells exceeds the {MAX_DISTINCT_D1_CELLS} cap",
            groups.len()
        )));
    }

    let mut epochs = HashMap::new();
    for cell in &inventory.cells {
        if epochs.insert(cell.cell.clone(), cell.epoch).is_some() {
            return Err(D1VerifyError::Invalid(format!(
                "duplicate cell state for {}",
                cell.cell
            )));
        }
    }

    let mut plans = Vec::with_capacity(groups.len());
    for (index, group) in groups.into_iter().enumerate() {
        let root = artifact_cell_root(artifact, &group.cell)?;
        let mut owner: Option<PlannedObject> = None;
        let mut ltx = Vec::new();
        for object in &artifact.objects {
            let Some(relative) = object.key.strip_prefix(&root) else {
                continue;
            };
            if relative == "own.json" {
                if owner
                    .replace(PlannedObject {
                        object: object.clone(),
                        relative: relative.to_string(),
                    })
                    .is_some()
                {
                    return Err(D1VerifyError::Invalid(format!(
                        "two ownership records for {}",
                        group.cell
                    )));
                }
                if object.kind != "owner" {
                    return Err(D1VerifyError::UnexpectedObject {
                        cell: group.cell.clone(),
                        key: object.key.clone(),
                    });
                }
            } else if relative.starts_with("ltx/") && relative.len() > "ltx/".len() {
                if object.kind != "cell" {
                    return Err(D1VerifyError::UnexpectedObject {
                        cell: group.cell.clone(),
                        key: object.key.clone(),
                    });
                }
                ltx.push(PlannedObject {
                    object: object.clone(),
                    relative: relative.to_string(),
                });
            } else {
                return Err(D1VerifyError::UnexpectedObject {
                    cell: group.cell.clone(),
                    key: object.key.clone(),
                });
            }
        }
        if ltx.len() > MAX_OBJECTS_PER_CELL {
            return Err(D1VerifyError::Invalid(format!(
                "D1 cell {} has more than {MAX_OBJECTS_PER_CELL} LTX objects",
                group.cell
            )));
        }
        let cell_bytes = owner
            .as_ref()
            .map_or(0, |object| object.object.size)
            .saturating_add(ltx.iter().fold(0_u64, |total, object| {
                total.saturating_add(object.object.size)
            }));
        if cell_bytes > MAX_CELL_BYTES {
            return Err(D1VerifyError::Invalid(format!(
                "D1 cell {} carries {cell_bytes} bytes, above the {MAX_CELL_BYTES}-byte cap",
                group.cell
            )));
        }
        ltx.sort_by(|a, b| a.object.key.cmp(&b.object.key));

        match epochs.get(&group.cell).copied() {
            None => {
                if owner.is_some() || !ltx.is_empty() {
                    return Err(D1VerifyError::MissingExpectedState {
                        cell: group.cell.clone(),
                        detail:
                            "objects exist but the manifest records no durable epoch for the cell"
                                .into(),
                    });
                }
                plans.push(CellPlan::NeverMaterialized(group.declarations));
            }
            Some(epoch) => {
                let Some(owner) = owner else {
                    return Err(D1VerifyError::MissingOwner {
                        cell: group.cell.clone(),
                    });
                };
                plans.push(CellPlan::Verify(Box::new(PlannedCell {
                    cell: group.cell,
                    identity: group.identity,
                    declarations: group.declarations,
                    epoch,
                    owner,
                    ltx,
                    scratch_binding: format!("DB_{index}"),
                    scratch_database: format!("d1verify_{index}"),
                })));
            }
        }
    }
    Ok(plans)
}

fn validate_declaration(decl: &DeclaredD1) -> Result<(), D1VerifyError> {
    if decl.database.is_empty()
        || decl.database.contains('\0')
        || decl.database.len() > MAX_DATABASE_BYTES
    {
        return Err(D1VerifyError::Invalid(
            "a D1 display name is empty, contains NUL, or exceeds the serialization cap".into(),
        ));
    }
    if decl.identity.is_empty()
        || decl.identity.contains('\0')
        || decl.identity.len() > MAX_IDENTITY_BYTES
    {
        return Err(D1VerifyError::Invalid(
            "a D1 identity is empty, contains NUL, or exceeds the serialization cap".into(),
        ));
    }
    let expected = d1_cell_scope(&decl.identity);
    if decl.cell != expected {
        return Err(D1VerifyError::Invalid(format!(
            "D1 identity {:?} maps to cell {expected}, not the manifest's {}",
            decl.identity, decl.cell
        )));
    }
    Ok(())
}

fn validate_object_key(key: &str) -> Result<(), D1VerifyError> {
    if key.is_empty() || key.len() > 2048 || key.starts_with('/') || key.ends_with('/') {
        return Err(D1VerifyError::Invalid(format!(
            "artifact object key {key:?} is malformed"
        )));
    }
    if key
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(D1VerifyError::Invalid(format!(
            "artifact object key {key:?} has an unsupported character"
        )));
    }
    if key
        .split('/')
        .any(|segment| segment.is_empty() || segment == "..")
    {
        return Err(D1VerifyError::Invalid(format!(
            "artifact object key {key:?} has an empty or traversal segment"
        )));
    }
    Ok(())
}

fn artifact_cell_root(artifact: &ArtifactGrant, cell: &str) -> Result<String, D1VerifyError> {
    let prefix = normalize_prefix(&artifact.prefix, "artifact prefix", true)?;
    let fleet = normalize_fleet_prefix(&artifact.fleet_prefix)?;
    let mut root = String::new();
    if !prefix.is_empty() {
        root.push_str(&prefix);
        root.push('/');
    }
    root.push_str(&fleet);
    root.push_str("cells/");
    root.push_str(cell);
    root.push('/');
    Ok(root)
}

fn d1_cell_scope(identity: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};

    let key: [u8; 32] = Sha256::digest(D1_NAMESPACE_KEY.as_bytes()).into();
    let mut id = [0_u8; 32];
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key size");
    mac.update(identity.as_bytes());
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

async fn run_verification(
    layout: &Layout,
    artifact: &ArtifactGrant,
    scratch: &ScratchGrant,
    runtime: &ScratchRuntime,
    plans: Vec<CellPlan>,
) -> Result<D1VerificationSet, D1VerifyError> {
    prepare_work_dir(layout, scratch, runtime)?;
    let plans = copy_cells(layout, artifact, scratch, plans).await?;
    write_inert_project(layout, &plans)?;
    deploy_inert(layout, scratch, runtime).await?;

    let mut node = ScratchNode::start(layout, scratch, runtime).await?;
    let export = export_dumps(layout, scratch, runtime, &plans, &node).await;
    let stop = node.stop(runtime.stop_budget_ms).await;
    // Always evaluate the stop certificate, even when the export failed: a
    // node that did not certify must never be reported as settled.
    let certified = drain_certified(stop).map_err(D1VerifyError::DrainUnproven);
    let d1 = export?;
    certified?;
    Ok(D1VerificationSet {
        d1,
        scratch_prefix: layout.scratch_prefix.clone(),
    })
}

fn prepare_work_dir(
    layout: &Layout,
    scratch: &ScratchGrant,
    runtime: &ScratchRuntime,
) -> Result<(), D1VerifyError> {
    let base = layout
        .work
        .parent()
        .ok_or_else(|| D1VerifyError::Invalid("scratch work dir has no parent".into()))?;
    std::fs::create_dir_all(base).map_err(D1VerifyError::Io)?;
    if layout.work.exists() {
        // Same operation id: this is exactly our directory. Remove it so a
        // retry cannot inherit a previous attempt's spool or state.
        let meta = std::fs::symlink_metadata(&layout.work).map_err(D1VerifyError::Io)?;
        if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
            return Err(D1VerifyError::Invalid(
                "scratch work path is not a plain directory".into(),
            ));
        }
        std::fs::remove_dir_all(&layout.work).map_err(D1VerifyError::Io)?;
    }
    for dir in [&layout.work, &layout.project, &layout.state, &layout.spool] {
        std::fs::create_dir_all(dir).map_err(D1VerifyError::Io)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&layout.work, std::fs::Permissions::from_mode(0o700))
            .map_err(D1VerifyError::Io)?;
    }
    // Before the first scratch write: a credential-free obligation that
    // binds this operation to its exact store, prefix and work directory.
    // A crash during copy/deploy is then reapable without trusting a later
    // caller-supplied prefix.
    write_obligation(
        layout,
        &Obligation {
            operation_id: layout.operation_id.clone(),
            scratch_prefix: layout.scratch_prefix.clone(),
            artifact_prefix: layout.artifact_prefix.clone(),
            endpoint: scratch.store.endpoint.clone(),
            bucket: scratch.store.bucket.clone(),
            work_dir: layout.work.to_string_lossy().into_owned(),
            ingress: 0,
            internal: 0,
            operator_token: String::new(),
            pid: None,
            stop_budget_ms: runtime.stop_budget_ms,
        },
    )
}

async fn copy_cells(
    layout: &Layout,
    artifact: &ArtifactGrant,
    scratch: &ScratchGrant,
    plans: Vec<CellPlan>,
) -> Result<Vec<PlannedCell>, D1VerifyError> {
    let mut out = Vec::new();
    for plan in plans {
        let CellPlan::Verify(plan) = plan else {
            continue;
        };
        let owner_bytes = copy_one(
            layout,
            artifact,
            scratch,
            &plan.cell,
            &plan.owner.object,
            &plan.owner.relative,
            true,
        )
        .await?
        .expect("owner bytes requested");
        if owner_bytes.len() > MAX_OWNER_BYTES {
            return Err(D1VerifyError::ObjectMismatch {
                key: plan.owner.object.key.clone(),
                detail: format!(
                    "ownership record is {} bytes, above the {MAX_OWNER_BYTES}-byte cap",
                    owner_bytes.len()
                ),
            });
        }
        let owner: OwnerWire =
            serde_json::from_slice(&owner_bytes).map_err(|_| D1VerifyError::ObjectMismatch {
                key: plan.owner.object.key.clone(),
                detail: "ownership record is not a valid {\"node\",\"epoch\"} object".into(),
            })?;
        if !owner.node.is_empty() || owner.epoch != plan.epoch {
            return Err(D1VerifyError::ObjectMismatch {
                key: plan.owner.object.key.clone(),
                detail: format!(
                    "ownership record must be blank at the manifest epoch {} (found node {:?}, epoch {})",
                    plan.epoch, owner.node, owner.epoch
                ),
            });
        }
        for object in &plan.ltx {
            copy_one(
                layout,
                artifact,
                scratch,
                &plan.cell,
                &object.object,
                &object.relative,
                false,
            )
            .await?;
        }
        out.push(*plan);
    }
    Ok(out)
}

async fn copy_one(
    layout: &Layout,
    artifact: &ArtifactGrant,
    scratch: &ScratchGrant,
    cell: &str,
    object: &VerifiedObject,
    relative: &str,
    keep_bytes: bool,
) -> Result<Option<Vec<u8>>, D1VerifyError> {
    let spool = transfer::spool_path(&layout.spool, "object");
    let fetched = transfer::fetch_to_file(&artifact.store, &artifact.keys, &object.key, &spool)
        .await
        .map_err(|error| match error {
            transfer::TransferError::MissingSource { .. } => D1VerifyError::MissingExpectedState {
                cell: cell.to_string(),
                detail: format!("artifact object {} is missing", object.key),
            },
            other => D1VerifyError::Transfer(other),
        })?;
    if fetched.size != object.size || fetched.sha256 != object.sha256 {
        let _ = tokio::fs::remove_file(&spool).await;
        return Err(D1VerifyError::ObjectMismatch {
            key: object.key.clone(),
            detail: format!(
                "expected {} bytes / {}, got {} bytes / {}",
                object.size, object.sha256, fetched.size, fetched.sha256
            ),
        });
    }
    compare_headers(&object.key, &object.headers, &fetched.headers)?;
    if keep_bytes && fetched.size > MAX_OWNER_BYTES as u64 {
        let _ = tokio::fs::remove_file(&spool).await;
        return Err(D1VerifyError::ObjectMismatch {
            key: object.key.clone(),
            detail: format!(
                "ownership record is {} bytes, above the {MAX_OWNER_BYTES}-byte cap",
                fetched.size
            ),
        });
    }
    let bytes = if keep_bytes {
        Some(tokio::fs::read(&spool).await.map_err(D1VerifyError::Io)?)
    } else {
        None
    };
    let scratch_key = format!("{}/cells/{cell}/{relative}", layout.scratch_prefix);
    transfer::put_file(
        &scratch.store,
        &scratch.keys,
        &scratch_key,
        &spool,
        fetched.size,
        &fetched.headers,
    )
    .await?;
    transfer::verify(&scratch.store, &scratch.keys, &scratch_key, &fetched).await?;
    let _ = tokio::fs::remove_file(&spool).await;
    Ok(bytes)
}

fn compare_headers(
    key: &str,
    expected: &BTreeMap<String, String>,
    actual: &[(String, String)],
) -> Result<(), D1VerifyError> {
    let actual = transfer::header_map(actual);
    for (name, value) in expected {
        match actual.get(name) {
            Some(found) if found == value => {}
            Some(found) => {
                return Err(D1VerifyError::ObjectMismatch {
                    key: key.to_string(),
                    detail: format!("header {name} is {found:?}, expected {value:?}"),
                });
            }
            None => {
                return Err(D1VerifyError::ObjectMismatch {
                    key: key.to_string(),
                    detail: format!("header {name} is missing"),
                });
            }
        }
    }
    for name in actual.keys() {
        if name.starts_with("x-amz-meta-") && !expected.contains_key(name) {
            return Err(D1VerifyError::ObjectMismatch {
                key: key.to_string(),
                detail: format!("unexpected metadata {name}"),
            });
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerWire {
    node: String,
    epoch: u64,
}

fn write_inert_project(layout: &Layout, plans: &[PlannedCell]) -> Result<(), D1VerifyError> {
    let mut databases = Vec::with_capacity(plans.len());
    for plan in plans {
        databases.push(serde_json::json!({
            "binding": plan.scratch_binding,
            "database_name": plan.scratch_database,
            // Always the canonical identity: the scratch local display name
            // is generated, so the CLI must resolve the same physical cell.
            "database_id": plan.identity,
        }));
    }
    let config = serde_json::json!({
        "name": "d1verify",
        "main": "worker.js",
        "no_bundle": true,
        "d1_databases": databases,
        // One static var keeps the deployment a normal Worker project
        // without asking esbuild to run.
        "vars": { "NOITE_D1_VERIFY": "1" },
    });
    let worker = b"export default { fetch() { return new Response(\"noite d1 verify\"); } };\n";
    std::fs::write(
        layout.project.join("wrangler.json"),
        serde_json::to_vec_pretty(&config)
            .map_err(|e| D1VerifyError::Internal(format!("encode inert config: {e}")))?,
    )
    .map_err(D1VerifyError::Io)?;
    std::fs::write(layout.project.join("worker.js"), worker).map_err(D1VerifyError::Io)?;
    Ok(())
}

fn cli_env(scratch: &ScratchGrant, home: &Path, operator_token: &str) -> Vec<(String, String)> {
    let mut env = fleet_env::store_env(
        &scratch.keys.access_key_id,
        &scratch.keys.secret_access_key,
        scratch.keys.session_token.as_deref(),
        &scratch.store.region,
        &scratch.store.endpoint,
    );
    env.extend(fleet_env::base_env(
        &home.to_string_lossy(),
        &fleet_env::runner_inherited(),
    ));
    env.push((OPERATOR_TOKEN_ENV.to_string(), operator_token.to_string()));
    env.push(("NO_COLOR".to_string(), "1".to_string()));
    env
}

fn as_env(owned: &[(String, String)]) -> Vec<(&str, &str)> {
    owned
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect()
}

fn bucket_for(
    store: &transfer::Store,
    keys: &transfer::Keys,
) -> Result<(Bucket, Credentials), D1VerifyError> {
    let endpoint: reqwest::Url = store
        .endpoint
        .parse()
        .map_err(|_| D1VerifyError::Internal("scratch endpoint is not a URL".into()))?;
    if !endpoint.username().is_empty() || endpoint.password().is_some() {
        return Err(D1VerifyError::Internal(
            "the scratch endpoint must not carry credentials".into(),
        ));
    }
    let bucket = Bucket::new(
        endpoint,
        UrlStyle::Path,
        store.bucket.clone(),
        store.region.clone(),
    )
    .map_err(|_| D1VerifyError::Internal("scratch endpoint cannot build a bucket".into()))?;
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

fn bucket_spec(store: &transfer::Store, prefix: &str) -> String {
    format!("s3://{}/{prefix}", store.bucket)
}

async fn deploy_inert(
    layout: &Layout,
    scratch: &ScratchGrant,
    runtime: &ScratchRuntime,
) -> Result<(), D1VerifyError> {
    let project = layout
        .project
        .to_str()
        .ok_or_else(|| D1VerifyError::Invalid("project path is not UTF-8".into()))?;
    let spec = bucket_spec(&scratch.store, &layout.scratch_prefix);
    let env = cli_env(scratch, &layout.work, &mint_operator_token());
    let env = as_env(&env);
    let args = [
        "deploy",
        project,
        "--bucket",
        spec.as_str(),
        "--endpoint",
        scratch.store.endpoint.as_str(),
        "--region",
        scratch.store.region.as_str(),
        "--json",
    ];
    let output = exec::run_cmd_output(
        &runtime.cello_bin,
        &args,
        Some(&layout.work),
        &env,
        runtime.deploy_timeout,
    )
    .await
    .map_err(|e| D1VerifyError::Deploy(format!("spawn: {e:#}")))?;
    if !output.status.success() {
        return Err(D1VerifyError::Deploy(tail(&output.stderr)));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let row: serde_json::Value = serde_json::from_str(text.trim()).map_err(|_| {
        D1VerifyError::Deploy(format!(
            "unparseable deploy output: {}",
            tail(&output.stdout)
        ))
    })?;
    if row.get("dry_run").and_then(serde_json::Value::as_bool) != Some(false)
        || row.get("staged").and_then(serde_json::Value::as_bool) != Some(false)
    {
        return Err(D1VerifyError::Deploy(
            "the inert deployment did not activate a version".into(),
        ));
    }
    Ok(())
}

fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.chars()
        .rev()
        .take(800)
        .collect::<String>()
        .chars()
        .rev()
        .collect()
}

fn drain_node_stream<R>(
    mut reader: R,
    sink: Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt as _;
        let mut buf = [0_u8; 4096];
        let mut pending = String::new();
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    pending.push_str(&String::from_utf8_lossy(&buf[..read]));
                    while let Some(index) = pending.find('\n') {
                        let line: String = pending.drain(..=index).collect();
                        let mut ring = sink.lock().expect("scratch log lock");
                        if ring.len() == 128 {
                            ring.pop_front();
                        }
                        ring.push_back(line.trim_end().to_string());
                    }
                }
            }
        }
    });
}

struct ScratchNode {
    child: Option<Child>,
    internal_port: u16,
    operator_token: String,
}

impl ScratchNode {
    async fn start(
        layout: &Layout,
        scratch: &ScratchGrant,
        runtime: &ScratchRuntime,
    ) -> Result<Self, D1VerifyError> {
        let (ingress, internal) = reserve_loopback_ports().await?;
        let token = mint_operator_token();
        let state = layout
            .state
            .to_str()
            .ok_or_else(|| D1VerifyError::Invalid("state dir is not UTF-8".into()))?;
        let mut env = fleet_env::store_env(
            &scratch.keys.access_key_id,
            &scratch.keys.secret_access_key,
            scratch.keys.session_token.as_deref(),
            &scratch.store.region,
            &scratch.store.endpoint,
        );
        env.extend(fleet_env::base_env(state, &fleet_env::runner_inherited()));
        let mut put = |key: &str, value: String| env.push((key.to_string(), value));
        put("CELLO_WATCH", state.to_string());
        put("CELLO_DURABILITY", "bucket".to_string());
        put(
            "CELLO_SHUTDOWN_TOTAL_MS",
            runtime.stop_budget_ms.to_string(),
        );
        put("CELLO_DEPLOY_POLL_S", "2".to_string());
        put("CELLO_TTL_MS", "30000".to_string());
        put("CELLO_ASSET_CACHE_DIR", format!("{state}/asset-cache"));
        put("CELLO_LOCAL_CACHE_MAX_BYTES", "0".to_string());
        put("CELLO_TRUST_FORWARDED_HEADERS", "1".to_string());
        put("RUST_LOG", "warn".to_string());
        put(OPERATOR_TOKEN_ENV, token.clone());
        put("DOCKER_HOST", fleet_env::DEAD_ENGINE_SOCKET.to_string());

        let spec = bucket_spec(&scratch.store, &layout.scratch_prefix);
        let listen = format!("127.0.0.1:{ingress}");
        let internal_addr = format!("127.0.0.1:{internal}");
        let mut command = Command::new(&runtime.cello_bin);
        command
            .arg0(format!(
                "noite-{}",
                scratch_node_tag(&layout.work, &layout.operation_id)
            ))
            .args([
                "--bucket",
                spec.as_str(),
                "--endpoint",
                scratch.store.endpoint.as_str(),
                "--region",
                scratch.store.region.as_str(),
                "--listen",
                listen.as_str(),
                "--internal-listen",
                internal_addr.as_str(),
                "--advertise",
                internal_addr.as_str(),
                "--require-drain-proof",
            ])
            .current_dir(&layout.work)
            .env_clear()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in &env {
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.as_std_mut().process_group(0);
        }
        let mut child = command
            .spawn()
            .map_err(|e| D1VerifyError::Node(format!("spawn Cello: {e}")))?;
        let log = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        if let Some(stderr) = child.stderr.take() {
            drain_node_stream(stderr, log.clone());
        }
        if let Some(stdout) = child.stdout.take() {
            drain_node_stream(stdout, log.clone());
        }
        let obligation = Obligation {
            operation_id: layout.operation_id.clone(),
            scratch_prefix: layout.scratch_prefix.clone(),
            artifact_prefix: layout.artifact_prefix.clone(),
            endpoint: scratch.store.endpoint.clone(),
            bucket: scratch.store.bucket.clone(),
            work_dir: layout.work.to_string_lossy().into_owned(),
            ingress,
            internal,
            operator_token: token.clone(),
            pid: child.id(),
            stop_budget_ms: runtime.stop_budget_ms,
        };
        if let Err(error) = write_obligation(layout, &obligation) {
            if let Some(pid) = child.id() {
                sigkill_tree(pid);
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            return Err(error);
        }

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .map_err(|e| D1VerifyError::Node(format!("health client: {e}")))?;
        let deadline = Instant::now() + runtime.startup_timeout;
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|e| D1VerifyError::Node(format!("wait: {e}")))?
            {
                if let Some(pid) = child.id() {
                    sigkill_tree(pid);
                }
                return Err(D1VerifyError::Node(format!(
                    "Cello exited during startup with {status}: {}",
                    log_tail(&log)
                )));
            }
            let url = format!("http://127.0.0.1:{ingress}/.well-known/cello/health");
            if let Ok(response) = client.get(url).send().await {
                if response.status().is_success() {
                    return Ok(Self {
                        child: Some(child),
                        internal_port: internal,
                        operator_token: token,
                    });
                }
            }
            if Instant::now() >= deadline {
                // Take the child so Drop's kill_on_drop cannot race the
                // caller's cleanup: kill the group and reap it now.
                if let Some(pid) = child.id() {
                    sigkill_tree(pid);
                }
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                return Err(D1VerifyError::Node(format!(
                    "Cello did not become healthy within {:?}: {}",
                    runtime.startup_timeout,
                    log_tail(&log)
                )));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    async fn stop(&mut self, stop_budget_ms: u64) -> StopOutcome {
        let Some(mut child) = self.child.take() else {
            return StopOutcome::Absent;
        };
        let pid = child.id();
        let requested = if let Some(pid) = pid {
            let client = match reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
            {
                Ok(client) => client,
                Err(_) => return self.kill(child, Some(pid)).await,
            };
            let url = format!(
                "http://127.0.0.1:{}/shutdown?handoff=preserve",
                self.internal_port
            );
            matches!(
                client
                    .post(url)
                    .bearer_auth(&self.operator_token)
                    .send()
                    .await,
                Ok(response) if response.status().is_success()
            )
        } else {
            false
        };
        if !requested {
            if let Some(pid) = pid {
                sigterm(pid);
            }
        }
        let term = Duration::from_millis(stop_budget_ms.max(5_000)) + Duration::from_secs(5);
        let outcome = match tokio::time::timeout(term, child.wait()).await {
            Ok(Ok(status)) => StopOutcome::Exited {
                code: status.code(),
                drain_proof: true,
            },
            Ok(Err(_)) => StopOutcome::Exited {
                code: None,
                drain_proof: true,
            },
            Err(_) => {
                if let Some(pid) = pid {
                    sigkill_tree(pid);
                }
                let _ = tokio::time::timeout(STOP_KILL_BUDGET, child.wait()).await;
                StopOutcome::Killed
            }
        };
        // Kill any orphaned worker still holding the group, exactly like the
        // fleet supervisor. The leader is reaped above; this is the group.
        if let Some(pid) = pid {
            sigkill_tree(pid);
        }
        outcome
    }

    async fn kill(&self, mut child: Child, pid: Option<u32>) -> StopOutcome {
        if let Some(pid) = pid {
            sigkill_tree(pid);
        }
        let _ = tokio::time::timeout(STOP_KILL_BUDGET, child.wait()).await;
        StopOutcome::Killed
    }
}

async fn export_dumps(
    layout: &Layout,
    scratch: &ScratchGrant,
    runtime: &ScratchRuntime,
    plans: &[PlannedCell],
    node: &ScratchNode,
) -> Result<Vec<D1Verification>, D1VerifyError> {
    let project = layout
        .project
        .to_str()
        .ok_or_else(|| D1VerifyError::Invalid("project path is not UTF-8".into()))?;
    let spec = bucket_spec(&scratch.store, &layout.scratch_prefix);
    let env = cli_env(scratch, &layout.work, &node.operator_token);
    let env = as_env(&env);
    let mut out = Vec::with_capacity(plans.len());
    for (index, plan) in plans.iter().enumerate() {
        let dump = layout.work.join(format!("dump-{index}.sql"));
        let _ = std::fs::remove_file(&dump);
        let dump_text = dump
            .to_str()
            .ok_or_else(|| D1VerifyError::Invalid("dump path is not UTF-8".into()))?
            .to_string();
        let args = [
            "d1",
            "export",
            plan.scratch_database.as_str(),
            project,
            "--bucket",
            spec.as_str(),
            "--endpoint",
            scratch.store.endpoint.as_str(),
            "--region",
            scratch.store.region.as_str(),
            "--output",
            dump_text.as_str(),
        ];
        let output = exec::run_cmd_output(
            &runtime.cello_bin,
            &args,
            Some(&layout.work),
            &env,
            runtime.export_timeout,
        )
        .await
        .map_err(|e| D1VerifyError::Node(format!("cello d1 export spawn: {e:#}")))?;
        if !output.status.success() {
            return Err(D1VerifyError::Node(format!(
                "cello d1 export {} failed: {}",
                plan.scratch_database,
                tail(&output.stderr)
            )));
        }
        let metadata = tokio::fs::metadata(&dump)
            .await
            .map_err(D1VerifyError::Io)?;
        if metadata.len() > MAX_DUMP_BYTES {
            return Err(D1VerifyError::DumpTooLarge {
                database: plan.scratch_database.clone(),
                bytes: metadata.len(),
                limit: MAX_DUMP_BYTES,
            });
        }
        let bytes = tokio::fs::read(&dump).await.map_err(D1VerifyError::Io)?;
        if bytes.len() as u64 > MAX_DUMP_BYTES {
            return Err(D1VerifyError::DumpTooLarge {
                database: plan.scratch_database.clone(),
                bytes: bytes.len() as u64,
                limit: MAX_DUMP_BYTES,
            });
        }
        let sha256 = transfer::sha256_hex(&bytes);
        let replay_db = layout.work.join(format!("replay-{index}.sqlite"));
        let report = replay_dump(
            &plan.scratch_database,
            &bytes,
            &replay_db,
            Instant::now() + REPLAY_BUDGET,
        )
        .await?;
        let dump = DumpReport {
            bytes: bytes.len() as u64,
            sha256,
            tables: report.tables,
            rows: report.rows,
            integrity: report.integrity,
        };
        // One physical export, one result per upstream declaration so every
        // binding/display alias is retained.
        for decl in &plan.declarations {
            out.push(D1Verification {
                binding: decl.binding.clone(),
                database: decl.database.clone(),
                identity: decl.identity.clone(),
                cell: decl.cell.clone(),
                outcome: D1Outcome::Verified,
                dump: Some(dump.clone()),
            });
        }
    }
    Ok(out)
}

#[derive(Debug, PartialEq, Eq)]
struct ReplayReport {
    tables: u64,
    rows: u64,
    integrity: String,
}

#[derive(Debug)]
enum ReplayFailure {
    Unsupported(String),
    Corrupt(String),
    Integrity(String),
    Io(String),
}

impl std::fmt::Display for ReplayFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(detail)
            | Self::Corrupt(detail)
            | Self::Integrity(detail)
            | Self::Io(detail) => f.write_str(detail),
        }
    }
}

async fn replay_dump(
    database: &str,
    dump: &[u8],
    db_path: &Path,
    deadline: Instant,
) -> Result<ReplayReport, D1VerifyError> {
    let db = db_path.to_path_buf();
    let dump = dump.to_vec();
    let handle = tokio::task::spawn_blocking(move || replay_dump_inner(&db, &dump, deadline));
    match handle.await {
        Ok(Ok(report)) => Ok(report),
        Ok(Err(ReplayFailure::Unsupported(detail))) => Err(D1VerifyError::DumpUnsupported {
            database: database.to_string(),
            detail,
        }),
        Ok(Err(ReplayFailure::Corrupt(detail))) => Err(D1VerifyError::DumpCorrupt {
            database: database.to_string(),
            detail,
        }),
        Ok(Err(ReplayFailure::Integrity(detail))) => Err(D1VerifyError::IntegrityFailed {
            database: database.to_string(),
            detail,
        }),
        Ok(Err(ReplayFailure::Io(detail))) => Err(D1VerifyError::Internal(detail)),
        Err(error) => Err(D1VerifyError::Internal(format!(
            "D1 replay task failed: {error}"
        ))),
    }
}

fn replay_dump_inner(
    db_path: &Path,
    dump: &[u8],
    deadline: Instant,
) -> Result<ReplayReport, ReplayFailure> {
    use rusqlite::{Connection, OpenFlags};

    // A private, newly created file: create_new refuses an existing path and
    // a symlink, so the replay can never write over another operation's file.
    {
        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options
            .open(db_path)
            .map_err(|e| ReplayFailure::Io(format!("create replay db: {e}")))?;
        file.write_all(b"")
            .map_err(|e| ReplayFailure::Io(format!("create replay db: {e}")))?;
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| ReplayFailure::Io(format!("open replay db: {e}")))?;
    let interrupt = conn.get_interrupt_handle();
    let stop = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if Instant::now() >= deadline {
                    interrupt.interrupt();
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let result = (|| {
        conn.execute_batch(
            "PRAGMA journal_mode = MEMORY;\
             PRAGMA synchronous = OFF;\
             PRAGMA temp_store = MEMORY;\
             PRAGMA page_size = 4096;\
             PRAGMA max_page_count = 65536;",
        )
        .map_err(|e| ReplayFailure::Io(format!("prepare replay db: {e}")))?;
        // Start the one replay transaction before installing the authorizer:
        // tenant SQL may not issue BEGIN/COMMIT of its own.
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| ReplayFailure::Io(format!("begin replay: {e}")))?;
        conn.authorizer(Some(authorize_replay))
            .map_err(|e| ReplayFailure::Io(format!("install replay guard: {e}")))?;
        let text = std::str::from_utf8(dump)
            .map_err(|_| ReplayFailure::Unsupported("dump is not UTF-8 SQL".into()))?;
        if text.contains('\0') {
            return Err(ReplayFailure::Unsupported("dump contains NUL bytes".into()));
        }
        let applied = conn.execute_batch(text);
        conn.authorizer(
            None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
        )
        .map_err(|e| ReplayFailure::Io(format!("remove replay guard: {e}")))?;
        match applied {
            Ok(()) => {}
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                let text = error.to_string();
                if text.contains("not authorized") || text.contains("interrupted") {
                    return Err(ReplayFailure::Unsupported(format!(
                        "statement refused by the replay guard: {text}"
                    )));
                }
                return Err(ReplayFailure::Corrupt(format!("replay failed: {text}")));
            }
        }
        conn.execute_batch("COMMIT")
            .map_err(|e| ReplayFailure::Corrupt(format!("commit replay: {e}")))?;

        require_integrity_ok(integrity_rows(&conn)?)?;
        let (tables, rows) = table_and_row_counts(&conn)?;
        Ok(ReplayReport {
            tables,
            rows,
            integrity: "ok".to_string(),
        })
    })();
    stop.store(true, Ordering::Relaxed);
    let _ = watchdog.join();
    let _ = conn.close();
    if result.is_err() {
        let _ = std::fs::remove_file(db_path);
    }
    result
}

fn require_integrity_ok(rows: Vec<String>) -> Result<String, ReplayFailure> {
    if rows == ["ok"] {
        Ok("ok".to_string())
    } else {
        Err(ReplayFailure::Integrity(format!(
            "PRAGMA integrity_check reported {} row(s): {}",
            rows.len(),
            rows.join("; ")
        )))
    }
}

fn integrity_rows(conn: &rusqlite::Connection) -> Result<Vec<String>, ReplayFailure> {
    let mut statement = conn
        .prepare("PRAGMA integrity_check")
        .map_err(|e| ReplayFailure::Integrity(format!("prepare integrity_check: {e}")))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| ReplayFailure::Integrity(format!("run integrity_check: {e}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| ReplayFailure::Integrity(format!("read integrity_check: {e}")))?);
        if out.len() > 8 {
            break;
        }
    }
    Ok(out)
}

fn table_and_row_counts(conn: &rusqlite::Connection) -> Result<(u64, u64), ReplayFailure> {
    let mut statement = conn
        .prepare(
            "SELECT name FROM sqlite_schema \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
             ORDER BY name",
        )
        .map_err(|e| ReplayFailure::Integrity(format!("list replayed tables: {e}")))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| ReplayFailure::Integrity(format!("list replayed tables: {e}")))?;
    let mut tables = 0_u64;
    let mut rows = 0_u64;
    for name in names {
        let name = name.map_err(|e| ReplayFailure::Integrity(format!("read table name: {e}")))?;
        tables += 1;
        if tables > 4096 {
            return Err(ReplayFailure::Unsupported(
                "replayed database has more than 4096 tables".into(),
            ));
        }
        let quoted = format!("\"{}\"", name.replace('"', "\"\""));
        let sql = format!("SELECT count(*) FROM {quoted}");
        // A virtual table whose module is absent or whose scan refuses does
        // not make the logical dump invalid; the row count is a report field,
        // not a consistency proof.
        if let Ok(count) = conn.query_row(&sql, [], |row| row.get::<_, i64>(0)) {
            rows = rows.saturating_add(count.max(0) as u64);
        }
    }
    Ok((tables, rows))
}

/// The replay authorizer: a narrow port of Cello 0.3.9
/// `storage::authorize_sql`, with every pragma denied (the dump is data-only)
/// and no database-level exemption. It blocks host-file access (`ATTACH`,
/// `VACUUM INTO`, `load_extension`), temp objects, reserved tables and
/// unknown virtual-table modules; an unsupported dump fails closed.
fn authorize_replay(context: rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization {
    use rusqlite::hooks::{AuthAction, Authorization};

    let prohibited = match context.action {
        AuthAction::Transaction { .. }
        | AuthAction::Savepoint { .. }
        | AuthAction::Attach { .. }
        | AuthAction::Detach { .. }
        | AuthAction::CreateTempIndex { .. }
        | AuthAction::CreateTempTable { .. }
        | AuthAction::CreateTempTrigger { .. }
        | AuthAction::CreateTempView { .. }
        | AuthAction::DropTempIndex { .. }
        | AuthAction::DropTempTable { .. }
        | AuthAction::DropTempTrigger { .. }
        | AuthAction::DropTempView { .. } => true,
        // A logical dump is schema and DML only. Every pragma is denied:
        // `writable_schema`, `journal_mode`, `temp_store` and the rest have
        // no place in a restored database, and `integrity_check` runs after
        // this authorizer is removed, on our own connection.
        AuthAction::Pragma { .. } => true,
        // Native module code. fts5 is compiled into the bundled SQLite and
        // is what Cello exports; vec0 is listed by Cello but is not present
        // here, so its CREATE fails closed as unsupported. Anything else is
        // refused before it can load.
        AuthAction::CreateVtable { module_name, .. } => {
            !matches_ignore_case(module_name, &["fts5", "fts5vocab", "vec0"])
        }
        AuthAction::Function { function_name } => matches_ignore_case(
            function_name,
            &["load_extension", "sqlite_version", "sqlite_source_id"],
        ),
        _ => false,
    };
    if prohibited {
        return Authorization::Deny;
    }
    let reserved = match context.action {
        AuthAction::Unknown { arg1, arg2, .. } => {
            arg1.is_some_and(reserved_sql_name) || arg2.is_some_and(reserved_sql_name)
        }
        AuthAction::CreateIndex {
            index_name,
            table_name,
        }
        | AuthAction::CreateTempIndex {
            index_name,
            table_name,
        }
        | AuthAction::DropIndex {
            index_name,
            table_name,
        }
        | AuthAction::DropTempIndex {
            index_name,
            table_name,
        } => reserved_sql_name(index_name) || reserved_sql_name(table_name),
        AuthAction::CreateTrigger {
            trigger_name,
            table_name,
        }
        | AuthAction::CreateTempTrigger {
            trigger_name,
            table_name,
        }
        | AuthAction::DropTrigger {
            trigger_name,
            table_name,
        }
        | AuthAction::DropTempTrigger {
            trigger_name,
            table_name,
        } => reserved_sql_name(trigger_name) || reserved_sql_name(table_name),
        AuthAction::CreateTable { table_name }
        | AuthAction::CreateTempTable { table_name }
        | AuthAction::Delete { table_name }
        | AuthAction::DropTable { table_name }
        | AuthAction::DropTempTable { table_name }
        | AuthAction::Insert { table_name } => reserved_sql_name(table_name),
        AuthAction::Analyze { .. } => false,
        AuthAction::CreateView { view_name }
        | AuthAction::CreateTempView { view_name }
        | AuthAction::DropView { view_name }
        | AuthAction::DropTempView { view_name } => reserved_sql_name(view_name),
        AuthAction::Read {
            table_name,
            column_name,
        }
        | AuthAction::Update {
            table_name,
            column_name,
        } => reserved_sql_name(table_name) || reserved_sql_name(column_name),
        AuthAction::AlterTable {
            database_name,
            table_name,
        } => reserved_sql_name(database_name) || reserved_sql_name(table_name),
        AuthAction::CreateVtable { table_name, .. } | AuthAction::DropVtable { table_name, .. } => {
            reserved_sql_name(table_name)
        }
        AuthAction::Reindex { index_name } => reserved_sql_name(index_name),
        _ => false,
    } || context.database_name.is_some_and(reserved_sql_name)
        || context.accessor.is_some_and(reserved_sql_name);

    if reserved {
        Authorization::Deny
    } else {
        Authorization::Allow
    }
}

fn reserved_sql_name(name: &str) -> bool {
    name.get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(RESERVED_TABLE_PREFIX))
        || LTX_CONTROL_TABLES
            .iter()
            .any(|table| name.eq_ignore_ascii_case(table))
}

fn matches_ignore_case(value: &str, expected: &[&str]) -> bool {
    expected.iter().any(|item| value.eq_ignore_ascii_case(item))
}

async fn reserve_loopback_ports() -> Result<(u16, u16), D1VerifyError> {
    // Bind both at once so they are distinct, then release them for Cello.
    // The window is small; a bind race fails startup cleanly and the
    // operation is rejected, never run against the wrong port.
    let first = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| D1VerifyError::Node(format!("reserve ingress port: {e}")))?;
    let second = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| D1VerifyError::Node(format!("reserve internal port: {e}")))?;
    let ingress = first
        .local_addr()
        .map_err(|e| D1VerifyError::Node(format!("read ingress port: {e}")))?
        .port();
    let internal = second
        .local_addr()
        .map_err(|e| D1VerifyError::Node(format!("read internal port: {e}")))?
        .port();
    drop(first);
    drop(second);
    Ok((ingress, internal))
}

fn sigterm(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Per-runner instance token scoping a scratch node's identity to the runner
/// that started it: hex of the SHA-256 of the operation work dir. Two
/// runners (or two tests) never share a work dir, so a sweep scoped to this
/// token cannot SIGTERM a foreign node even when the scratch prefixes are
/// identical. The raw path is never embedded: one work dir can be a string
/// prefix of another (`/tmp/a`, `/tmp/a2`), while the hashes do not nest.
fn node_instance_token(work: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(work.as_os_str().as_encoded_bytes());
    let digest = hasher.finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// The arg0 tag stamped on every scratch node this runner starts, and the
/// only pattern its stray sweep matches: the owning work dir's token plus
/// the operation id. The `d1verify` marker stays so operators grepping ps
/// still find scratch nodes.
fn scratch_node_tag(work: &Path, operation_id: &str) -> String {
    format!("d1verify-{}-{operation_id}", node_instance_token(work))
}

fn pid_is_scratch_node(pid: u32, node_tag: &str) -> bool {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let cmdline = String::from_utf8_lossy(&bytes);
    cmdline_has_node_tag(&cmdline, node_tag)
}

/// The node tag must end at a path/argument boundary. A bare substring
/// match would let operation `op` reap operation `op2`'s node because
/// `d1verify-<token>-op` is a prefix of `d1verify-<token>-op2`.
fn cmdline_has_node_tag(cmdline: &str, node_tag: &str) -> bool {
    let mut rest = cmdline;
    while let Some(index) = rest.find(node_tag) {
        let after = &rest[index + node_tag.len()..];
        match after.chars().next() {
            None => return true,
            Some(next) if !(next.is_ascii_alphanumeric() || next == '-' || next == '_') => {
                return true;
            }
            Some(_) => rest = &rest[index + 1..],
        }
    }
    false
}

async fn kill_stray_scratch_nodes(node_tag: &str) {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    let own = std::process::id();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own || !pid_is_scratch_node(pid, node_tag) {
            continue;
        }
        sigterm(pid);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Give the orderly SIGTERMs a moment, then remove anything still there.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid != own && pid_is_scratch_node(pid, node_tag) {
            sigkill_tree(pid);
        }
    }
}

async fn wait_or_kill(pid: u32, budget: Duration) {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    sigkill_tree(pid);
}

#[derive(Debug, Serialize, Deserialize)]
struct Obligation {
    operation_id: String,
    scratch_prefix: String,
    artifact_prefix: String,
    endpoint: String,
    bucket: String,
    work_dir: String,
    ingress: u16,
    internal: u16,
    operator_token: String,
    pid: Option<u32>,
    stop_budget_ms: u64,
}

impl Obligation {
    fn term_budget(&self) -> Duration {
        Duration::from_millis(self.stop_budget_ms.max(5_000)) + Duration::from_secs(5)
    }
}

fn write_obligation(layout: &Layout, obligation: &Obligation) -> Result<(), D1VerifyError> {
    let path = layout.work.join("obligation.json");
    let temp = layout.work.join("obligation.json.tmp");
    let bytes = serde_json::to_vec(obligation)
        .map_err(|e| D1VerifyError::Internal(format!("encode obligation: {e}")))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&temp).map_err(D1VerifyError::Io)?;
    use std::io::Write as _;
    file.write_all(&bytes).map_err(D1VerifyError::Io)?;
    file.sync_all().map_err(D1VerifyError::Io)?;
    std::fs::rename(&temp, &path).map_err(D1VerifyError::Io)?;
    // Persist the rename itself before anything can write scratch objects.
    if let Ok(dir) = std::fs::File::open(&layout.work) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn log_tail(log: &Arc<std::sync::Mutex<std::collections::VecDeque<String>>>) -> String {
    let ring = log.lock().expect("scratch log lock");
    ring.iter()
        .rev()
        .take(8)
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ")
}

async fn reap_owned(layout: &Layout, scratch: &ScratchGrant) -> Result<(), D1VerifyError> {
    delete_scratch_prefix(&scratch.store, &scratch.keys, &layout.scratch_prefix).await?;
    remove_work_dir(&layout.work_root, &layout.work, &layout.operation_id)?;
    Ok(())
}

fn remove_work_dir(root: &Path, work: &Path, operation_id: &str) -> Result<(), D1VerifyError> {
    if !work.exists() {
        return Ok(());
    }
    let meta = std::fs::symlink_metadata(work).map_err(D1VerifyError::Io)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(D1VerifyError::Cleanup(
            "refusing to remove a symlink or non-directory operation path".into(),
        ));
    }
    // Exact directory only: canonical equality also rejects a neighboring
    // operation reached through a parent alias or a symlink.
    let canonical_root = std::fs::canonicalize(root).map_err(D1VerifyError::Io)?;
    let expected = root.join("d1-verify").join(operation_id);
    let canonical_expected = std::fs::canonicalize(&expected).map_err(D1VerifyError::Io)?;
    let canonical_work = std::fs::canonicalize(work).map_err(D1VerifyError::Io)?;
    if canonical_work != canonical_expected
        || canonical_expected != canonical_root.join("d1-verify").join(operation_id)
    {
        return Err(D1VerifyError::Cleanup(
            "refusing to remove a directory other than this operation's".into(),
        ));
    }
    std::fs::remove_dir_all(&canonical_work).map_err(D1VerifyError::Io)
}

async fn delete_scratch_prefix(
    store: &transfer::Store,
    keys: &transfer::Keys,
    prefix: &str,
) -> Result<(), D1VerifyError> {
    let prefix = format!("{}/", prefix.trim_end_matches('/'));
    for _ in 0..3 {
        let listed = transfer::list(store, keys, &prefix).await?;
        if listed.is_empty() {
            return Ok(());
        }
        let (bucket, creds) = bucket_for(store, keys)?;
        for object in listed {
            let url = bucket
                .delete_object(Some(&creds), object.key.as_str())
                .sign(Duration::from_secs(3600));
            let response = crate::host::s3::http_client()
                .delete(url)
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map_err(|_| D1VerifyError::Cleanup(format!("delete {} failed", object.key)))?;
            if !response.status().is_success()
                && response.status() != reqwest::StatusCode::NOT_FOUND
            {
                return Err(D1VerifyError::Cleanup(format!(
                    "delete {} returned {}",
                    object.key,
                    response.status()
                )));
            }
        }
    }
    let remaining = transfer::list(store, keys, &prefix).await?;
    if remaining.is_empty() {
        Ok(())
    } else {
        Err(D1VerifyError::Cleanup(format!(
            "{} scratch object(s) remain under {prefix}",
            remaining.len()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::api::tests::Harness;
    use crate::config::{config_for_tests, TransferScratch};
    use crate::credentials::{
        release_transfer_scratch, transfer_scratch_credentials, CredentialProvider, Credentials,
        MintedKey, ProviderSetting, StoreAccess,
    };
    use crate::service::transfer::export::{
        CellView, Counts, D1View, DestinationView, ExportReceipt, GitView, Manifest, ObjectEntry,
        ProjectDoc, ProjectHead, SecretsView, SnapshotView, SourceView, WakeView, EXCLUDED,
        SNAPSHOT_DETAIL,
    };
    use crate::service::transfer::{destination_key, MANIFEST_FORMAT, PROJECT_FORMAT};
    use futures::future::BoxFuture;
    use std::sync::Mutex;

    /// One production mint observed by the delegating test provider. It keeps
    /// only the issued key material so the fixture can reuse the real
    /// production key; the store, provider and acknowledgements are the real
    /// ones.
    struct ObservedMint {
        bucket: String,
        prefix: String,
        access_key: String,
        secret_key: String,
        session_token: Option<String>,
    }

    /// Delegates every credential operation to the installed provider and
    /// records only successful mints in memory. Never prints or mocks a
    /// store/ack.
    struct ObservingProvider {
        inner: Arc<dyn CredentialProvider>,
        mints: Arc<Mutex<Vec<ObservedMint>>>,
    }

    impl CredentialProvider for ObservingProvider {
        fn name(&self) -> &'static str {
            self.inner.name()
        }

        fn install_tag(&self) -> &str {
            self.inner.install_tag()
        }

        fn mint<'a>(
            &'a self,
            bucket: &'a str,
            prefix: &'a str,
        ) -> BoxFuture<'a, anyhow::Result<MintedKey>> {
            Box::pin(async move {
                let minted = self.inner.mint(bucket, prefix).await?;
                self.mints.lock().unwrap().push(ObservedMint {
                    bucket: bucket.to_string(),
                    prefix: prefix.to_string(),
                    access_key: minted.access_key.clone(),
                    secret_key: minted.secret_key.clone(),
                    session_token: minted.session_token.clone(),
                });
                Ok(minted)
            })
        }

        fn revoke<'a>(&'a self, handle: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
            self.inner.revoke(handle)
        }

        fn manages(&self, handle: &str) -> bool {
            self.inner.manages(handle)
        }

        fn list_managed<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
            self.inner.list_managed()
        }
    }

    fn object(key: &str, bytes: &[u8]) -> VerifiedObject {
        VerifiedObject {
            kind: if key.ends_with("/own.json") {
                "owner"
            } else {
                "cell"
            }
            .to_string(),
            key: key.to_string(),
            size: bytes.len() as u64,
            sha256: transfer::sha256_hex(bytes),
            headers: BTreeMap::new(),
        }
    }

    fn grant(objects: Vec<VerifiedObject>) -> ArtifactGrant {
        ArtifactGrant {
            store: transfer::Store::new("http://127.0.0.1:1", "bucket", "us-east-1"),
            keys: transfer::Keys {
                access_key_id: "a".into(),
                secret_access_key: "b".into(),
                session_token: None,
            },
            prefix: "artifacts".into(),
            fleet_prefix: "fleets/app/".into(),
            objects,
        }
    }

    fn declaration(binding: Option<&str>, database: &str, identity: &str) -> DeclaredD1 {
        DeclaredD1 {
            binding: binding.map(str::to_string),
            database: database.to_string(),
            identity: identity.to_string(),
            cell: d1_cell_scope(identity),
        }
    }

    /// The production scoped-credential bookkeeping needs the runner's own
    /// schema: minting records the key row before it is returned.
    async fn mint_pool() -> sqlx::SqlitePool {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        sqlx::query(include_str!("../../schema.sql"))
            .execute(&pool)
            .await
            .expect("test schema");
        pool
    }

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
    }

    #[test]
    fn identity_uses_database_id_and_falls_back_to_the_name() {
        // `database_id` wins: the cell is derived from the id, not the name.
        let with_id = declaration(Some("DB"), "orders", "id-123");
        assert_eq!(
            with_id.cell,
            d1_cell_scope("id-123"),
            "an id-bearing declaration maps by id"
        );
        assert_ne!(with_id.cell, d1_cell_scope("orders"));
        let inventory = D1Inventory {
            declarations: vec![with_id],
            cells: vec![],
        };
        let plans = plan_cells(&grant(vec![]), &inventory).expect("plan");
        assert!(matches!(plans[0], CellPlan::NeverMaterialized(_)));

        // No id: the display name is the identity, exactly Cello's fallback.
        let by_name = declaration(Some("DB"), "orders", "orders");
        assert_eq!(by_name.cell, d1_cell_scope("orders"));

        // A manifest cell that does not match the identity is refused.
        let mut wrong = declaration(Some("DB"), "orders", "orders");
        wrong.cell = d1_cell_scope("other");
        let error = plan_cells(
            &grant(vec![]),
            &D1Inventory {
                declarations: vec![wrong],
                cells: vec![],
            },
        )
        .expect_err("mismatched cell");
        assert!(matches!(error, D1VerifyError::Invalid(_)));
    }

    #[test]
    fn alias_declarations_group_into_one_physical_cell() {
        let identity = "id-alias";
        let cell = d1_cell_scope(identity);
        let root = artifact_cell_root(&grant(vec![]), &cell).unwrap();
        let objects = vec![
            object(&format!("{root}own.json"), br#"{"node":"","epoch":4}"#),
            object(&format!("{root}ltx/e4/a.l0"), b"ltx"),
        ];
        let inventory = D1Inventory {
            declarations: vec![
                DeclaredD1 {
                    binding: Some("ORDERS".into()),
                    database: "orders".into(),
                    identity: identity.into(),
                    cell: cell.clone(),
                },
                DeclaredD1 {
                    binding: Some("ORDERS_ALIAS".into()),
                    database: "orders-alias".into(),
                    identity: identity.into(),
                    cell: cell.clone(),
                },
            ],
            cells: vec![D1CellState {
                cell: cell.clone(),
                epoch: 4,
            }],
        };
        let plans = plan_cells(&grant(objects), &inventory).expect("alias group");
        assert_eq!(plans.len(), 1);
        let CellPlan::Verify(plan) = &plans[0] else {
            panic!("expected one physical cell");
        };
        assert_eq!(plan.declarations.len(), 2);
        assert_eq!(plan.scratch_binding, "DB_0");
        assert_eq!(plan.scratch_database, "d1verify_0");

        let root_dir = std::env::temp_dir().join(format!("d1-alias-{}", crate::models::new_id()));
        let artifact = grant(vec![]);
        let scratch = ScratchGrant {
            store: transfer::Store::new("http://127.0.0.1:1", "b", "r"),
            keys: transfer::Keys {
                access_key_id: "a".into(),
                secret_access_key: "b".into(),
                session_token: None,
            },
            prefix: "scratch".into(),
        };
        let runtime = ScratchRuntime::with_budget("/bin/true", &root_dir, 25_000);
        let layout = Layout::new("op", &artifact, &scratch, &runtime).unwrap();
        std::fs::create_dir_all(&layout.project).unwrap();
        write_inert_project(&layout, std::slice::from_ref(plan.as_ref())).unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(layout.project.join("wrangler.json")).unwrap())
                .unwrap();
        let databases = config["d1_databases"].as_array().unwrap();
        assert_eq!(databases.len(), 1);
        assert_eq!(databases[0]["binding"], "DB_0");
        assert_eq!(databases[0]["database_name"], "d1verify_0");
        assert_eq!(databases[0]["database_id"], identity);
        let _ = std::fs::remove_dir_all(&root_dir);
    }

    #[test]
    fn duplicate_physical_cell_states_are_refused() {
        let decl = declaration(Some("DB"), "orders", "orders");
        let error = plan_cells(
            &grant(vec![]),
            &D1Inventory {
                declarations: vec![decl.clone()],
                cells: vec![
                    D1CellState {
                        cell: decl.cell.clone(),
                        epoch: 1,
                    },
                    D1CellState {
                        cell: decl.cell.clone(),
                        epoch: 2,
                    },
                ],
            },
        )
        .expect_err("duplicate cell state");
        assert!(matches!(error, D1VerifyError::Invalid(_)));
    }

    #[test]
    fn absent_state_is_not_the_same_as_missing_expected_state() {
        let decl = declaration(Some("DB"), "orders", "orders");
        let root = artifact_cell_root(&grant(vec![]), &decl.cell).unwrap();

        // Declared but never materialized: no cell epoch, no objects.
        let plans = plan_cells(
            &grant(vec![]),
            &D1Inventory {
                declarations: vec![decl.clone()],
                cells: vec![],
            },
        )
        .unwrap();
        assert!(matches!(plans[0], CellPlan::NeverMaterialized(_)));

        // A durable epoch but no owner object is missing expected state.
        let error = plan_cells(
            &grant(vec![]),
            &D1Inventory {
                declarations: vec![decl.clone()],
                cells: vec![D1CellState {
                    cell: decl.cell.clone(),
                    epoch: 7,
                }],
            },
        )
        .expect_err("missing owner");
        assert!(matches!(error, D1VerifyError::MissingOwner { .. }));

        // Objects without a recorded epoch are not silently discarded.
        let error = plan_cells(
            &grant(vec![object(
                &format!("{root}own.json"),
                br#"{"node":"","epoch":7}"#,
            )]),
            &D1Inventory {
                declarations: vec![decl.clone()],
                cells: vec![],
            },
        )
        .expect_err("objects without epoch");
        assert!(matches!(error, D1VerifyError::MissingExpectedState { .. }));
    }

    #[test]
    fn only_matching_d1_cell_objects_are_selected() {
        let decl = declaration(Some("DB"), "orders", "orders");
        let other = d1_cell_scope("other");
        let root = artifact_cell_root(&grant(vec![]), &decl.cell).unwrap();
        let other_root = artifact_cell_root(&grant(vec![]), &other).unwrap();
        let objects = vec![
            object(&format!("{root}own.json"), br#"{"node":"","epoch":3}"#),
            object(&format!("{root}ltx/e3/a.l0"), b"ltx"),
            // Another cell in the same export must never reach scratch.
            object(
                &format!("{other_root}own.json"),
                br#"{"node":"","epoch":1}"#,
            ),
            object(&format!("{other_root}ltx/e1/b.l0"), b"other"),
            // A sibling artifact outside any cell is not ours either.
            object("artifacts/fleets/app/project.json", b"{}"),
        ];
        let plans = plan_cells(
            &grant(objects),
            &D1Inventory {
                declarations: vec![decl.clone()],
                cells: vec![D1CellState {
                    cell: decl.cell.clone(),
                    epoch: 3,
                }],
            },
        )
        .unwrap();
        let CellPlan::Verify(plan) = &plans[0] else {
            panic!("expected a verified cell");
        };
        assert_eq!(plan.owner.object.key, format!("{root}own.json"));
        assert_eq!(plan.ltx.len(), 1);
        assert_eq!(plan.ltx[0].object.key, format!("{root}ltx/e3/a.l0"));
        assert_eq!(plan.ltx[0].relative, "ltx/e3/a.l0");
    }

    #[test]
    fn unexpected_objects_inside_a_declared_cell_fail_closed() {
        let decl = declaration(Some("DB"), "orders", "orders");
        let root = artifact_cell_root(&grant(vec![]), &decl.cell).unwrap();
        for relative in ["wake.json", "ltx", "ltx/", "other/e1.l0"] {
            let error = plan_cells(
                &grant(vec![object(&format!("{root}{relative}"), b"x")]),
                &D1Inventory {
                    declarations: vec![decl.clone()],
                    cells: vec![D1CellState {
                        cell: decl.cell.clone(),
                        epoch: 1,
                    }],
                },
            )
            .expect_err(relative);
            assert!(
                matches!(
                    error,
                    D1VerifyError::UnexpectedObject { .. } | D1VerifyError::Invalid(_)
                ),
                "{relative}: {error:?}"
            );
        }
    }

    #[test]
    fn scratch_and_artifact_prefixes_must_not_overlap() {
        for (artifact, scratch) in [
            ("artifacts", "artifacts/d1-verify"),
            ("artifacts/x", "artifacts"),
            ("artifacts", "artifacts"),
            ("artifacts", ""),
        ] {
            let error = ensure_no_overlap(artifact, scratch).expect_err("overlap");
            assert!(matches!(error, D1VerifyError::Invalid(_)));
        }
        ensure_no_overlap("artifacts", "scratch").expect("siblings");
        ensure_no_overlap("", "scratch").expect("empty artifact root");
    }

    #[test]
    fn prefix_validation_refuses_traversal_and_control_characters() {
        for bad in ["../x", "a/../b", "a//b", "/abs", "a\nb", "a\\b"] {
            assert!(
                normalize_prefix(bad, "prefix", false).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert_eq!(normalize_prefix("a/b/", "prefix", false).unwrap(), "a/b");
        assert_eq!(normalize_prefix("", "prefix", true).unwrap(), "");
    }

    #[test]
    fn operation_ids_are_bounded_to_a_path_safe_charset() {
        for good in ["op", "op-1", "0", "a".repeat(64).as_str()] {
            validate_operation_id(good).unwrap();
        }
        for bad in ["", "Op", "op/1", "op_1", "../op", &"a".repeat(65)] {
            assert!(validate_operation_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn scratch_process_matching_stops_at_a_path_boundary() {
        let tag = "d1verify-0123456789abcdef-op";
        assert!(cmdline_has_node_tag(
            "noite-d1verify-0123456789abcdef-op\0--bucket\0s3://b/scratch/d1-verify/op",
            tag
        ));
        assert!(!cmdline_has_node_tag(
            "noite-d1verify-0123456789abcdef-op2\0--bucket\0s3://b/scratch/d1-verify/op2",
            tag
        ));
        assert!(!cmdline_has_node_tag(
            "noite-d1verify-0123456789abcdef-op-old",
            tag
        ));
        // A sibling runner's token never matches, even for the same op id.
        assert!(!cmdline_has_node_tag(
            "noite-d1verify-fedcba9876543210-op",
            tag
        ));
    }

    #[test]
    fn node_tags_are_scoped_to_the_work_dir() {
        let work_a = Path::new("/tmp/d1-a/d1-verify/op");
        let work_b = Path::new("/tmp/d1-b/d1-verify/op");
        let tag_a = scratch_node_tag(work_a, "op");
        // Same op id, different work dir: different token, no match either way.
        assert_ne!(tag_a, scratch_node_tag(work_b, "op"));
        assert!(!cmdline_has_node_tag(
            &scratch_node_tag(work_b, "op"),
            &tag_a
        ));
        assert!(cmdline_has_node_tag(&tag_a, &tag_a));
        // A work dir that is a string prefix of another still scopes cleanly.
        assert_ne!(
            scratch_node_tag(Path::new("/tmp/d1-a"), "op"),
            scratch_node_tag(Path::new("/tmp/d1-a2"), "op")
        );
    }

    #[test]
    fn a_certified_preserve_stop_is_required_to_settle() {
        assert!(drain_certified(StopOutcome::Exited {
            code: Some(0),
            drain_proof: true
        })
        .is_ok());
        for outcome in [
            StopOutcome::Absent,
            StopOutcome::Killed,
            StopOutcome::Exited {
                code: Some(0),
                drain_proof: false,
            },
            StopOutcome::Exited {
                code: Some(4),
                drain_proof: true,
            },
            StopOutcome::Exited {
                code: None,
                drain_proof: true,
            },
        ] {
            assert!(drain_certified(outcome).is_err(), "{outcome:?}");
        }
    }

    fn replay(bytes: &[u8]) -> Result<ReplayReport, ReplayFailure> {
        let dir = std::env::temp_dir().join(format!("d1-replay-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let result = replay_dump_inner(&path, bytes, Instant::now() + Duration::from_secs(30));
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    #[test]
    fn a_valid_logical_dump_replays_and_passes_integrity_check() {
        let dump = b"CREATE TABLE seed (id INTEGER PRIMARY KEY, value TEXT);\n\
                     INSERT INTO seed (id, value) VALUES (1, 'seeded');\n\
                     CREATE INDEX seed_value ON seed(value);\n";
        let report = replay(dump).expect("valid dump");
        assert_eq!(report.integrity, "ok");
        assert_eq!(report.tables, 1);
        assert_eq!(report.rows, 1);
    }

    #[test]
    fn corrupt_sql_is_refused() {
        let error = replay(b"CREATE TABLE broken (id INTEGER;\n").expect_err("corrupt");
        assert!(matches!(error, ReplayFailure::Corrupt(_)), "{error:?}");
    }

    #[test]
    fn non_utf8_and_nul_dumps_are_unsupported() {
        assert!(matches!(
            replay(b"CREATE TABLE t (id INTEGER);\0").expect_err("nul"),
            ReplayFailure::Unsupported(_)
        ));
        assert!(matches!(
            replay(&[0xff, 0xfe]).expect_err("utf8"),
            ReplayFailure::Unsupported(_)
        ));
    }

    #[test]
    fn replay_denies_host_file_access_and_pragmas() {
        for statement in [
            "ATTACH DATABASE '/tmp/noite-d1-verify-escape.db' AS escaped;",
            "PRAGMA journal_mode = DELETE;",
            "PRAGMA writable_schema = ON;",
            "CREATE TEMP TABLE leak (id INTEGER);",
            "SELECT load_extension('/tmp/evil');",
            "VACUUM INTO '/tmp/noite-d1-verify-vacuum.db';",
        ] {
            let dump = statement.as_bytes();
            let error = replay(dump).expect_err(statement);
            assert!(
                matches!(
                    error,
                    ReplayFailure::Unsupported(_) | ReplayFailure::Corrupt(_)
                ),
                "{statement}: {error:?}"
            );
            assert!(
                !Path::new("/tmp/noite-d1-verify-escape.db").exists()
                    && !Path::new("/tmp/noite-d1-verify-vacuum.db").exists(),
                "{statement} wrote a host file"
            );
        }
    }

    #[test]
    fn replay_denies_transaction_control_from_the_dump() {
        for statement in ["BEGIN;", "COMMIT;", "SAVEPOINT x;"] {
            let error = replay(statement.as_bytes()).expect_err(statement);
            assert!(
                matches!(
                    error,
                    ReplayFailure::Unsupported(_) | ReplayFailure::Corrupt(_)
                ),
                "{statement}: {error:?}"
            );
        }
    }

    #[test]
    fn replay_refuses_reserved_cello_tables() {
        for name in ["_cf_kv", "_litestream_seq", "_litestream_lock"] {
            let dump = format!("CREATE TABLE \"{name}\" (id INTEGER);");
            let error = replay(dump.as_bytes()).expect_err(name);
            assert!(
                matches!(
                    error,
                    ReplayFailure::Unsupported(_) | ReplayFailure::Corrupt(_)
                ),
                "{name}: {error:?}"
            );
        }
        // sqlite_sequence is the one internal table a dump legitimately
        // touches (AUTOINCREMENT counters).
        let dump = b"CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT);\n\
                     INSERT INTO t DEFAULT VALUES;\n\
                     DELETE FROM sqlite_sequence WHERE name = 't';\n\
                     INSERT INTO sqlite_sequence (name, seq) VALUES ('t', 9);\n";
        replay(dump).expect("sqlite_sequence is writable");
    }

    #[test]
    fn an_unsupported_virtual_table_fails_closed() {
        // fts5 is compiled in; vec0 is not. Both modules are named by Cello's
        // exporter, so the guard must allow the one and fail the other.
        replay(b"CREATE VIRTUAL TABLE f USING fts5(body);").expect("fts5 is available");
        let error = replay(b"CREATE VIRTUAL TABLE v USING vec0(embedding float[3]);")
            .expect_err("vec0 absent");
        assert!(
            matches!(
                error,
                ReplayFailure::Unsupported(_) | ReplayFailure::Corrupt(_)
            ),
            "{error:?}"
        );
        let error =
            replay(b"CREATE VIRTUAL TABLE x USING unknown_module(a);").expect_err("unknown module");
        assert!(
            matches!(
                error,
                ReplayFailure::Unsupported(_) | ReplayFailure::Corrupt(_)
            ),
            "{error:?}"
        );
    }

    #[test]
    fn integrity_result_must_be_exactly_ok() {
        assert_eq!(require_integrity_ok(vec!["ok".into()]).unwrap(), "ok");
        assert!(require_integrity_ok(vec!["row 1 missing from index".into()]).is_err());
        assert!(require_integrity_ok(vec!["ok".into(), "ok".into()]).is_err());
        assert!(require_integrity_ok(vec![]).is_err());

        // The real pragma on a healthy throwaway database is exactly one
        // `ok` row; the checker is wired to it, not a test-only stub.
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);")
            .unwrap();
        assert_eq!(integrity_rows(&conn).unwrap(), ["ok"]);
    }

    #[test]
    fn work_dir_cleanup_is_confined_to_the_operation_root() {
        let root = std::env::temp_dir().join(format!("d1-work-{}", crate::models::new_id()));
        std::fs::create_dir_all(root.join("d1-verify/op")).unwrap();
        remove_work_dir(&root, &root.join("d1-verify/op"), "op").expect("inside root");
        assert!(!root.join("d1-verify/op").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exact_ltx_relative_layout_is_preserved() {
        let decl = declaration(Some("DB"), "orders", "orders");
        let root = artifact_cell_root(&grant(vec![]), &decl.cell).unwrap();
        let nested = format!("{root}ltx/e3/nested/ltx/segment.ltx");
        let plans = plan_cells(
            &grant(vec![
                object(&format!("{root}own.json"), br#"{"node":"","epoch":3}"#),
                object(&nested, b"nested"),
            ]),
            &D1Inventory {
                declarations: vec![decl.clone()],
                cells: vec![D1CellState {
                    cell: decl.cell.clone(),
                    epoch: 3,
                }],
            },
        )
        .unwrap();
        let CellPlan::Verify(plan) = &plans[0] else {
            panic!("verified");
        };
        assert_eq!(plan.ltx[0].object.key, nested);
        assert_eq!(plan.ltx[0].relative, "ltx/e3/nested/ltx/segment.ltx");
    }

    fn scratch_grant(prefix: &str) -> ScratchGrant {
        ScratchGrant {
            store: transfer::Store::new("http://127.0.0.1:1", "bucket", "us-east-1"),
            keys: transfer::Keys {
                access_key_id: "a".into(),
                secret_access_key: "b".into(),
                session_token: None,
            },
            prefix: prefix.into(),
        }
    }

    #[test]
    fn obligation_exists_before_any_scratch_copy() {
        let root = std::env::temp_dir().join(format!("d1-oblig-{}", crate::models::new_id()));
        let artifact = grant(vec![]);
        let scratch = scratch_grant("scratch");
        let runtime = ScratchRuntime::with_budget("/bin/true", &root, 25_000);
        let layout = Layout::new("op", &artifact, &scratch, &runtime).unwrap();
        prepare_work_dir(&layout, &scratch, &runtime).unwrap();
        let obligation: Obligation =
            serde_json::from_slice(&std::fs::read(layout.work.join("obligation.json")).unwrap())
                .unwrap();
        assert_eq!(obligation.operation_id, "op");
        assert_eq!(obligation.scratch_prefix, layout.scratch_prefix);
        assert_eq!(obligation.artifact_prefix, "artifacts");
        assert_eq!(obligation.endpoint, scratch.store.endpoint);
        assert_eq!(obligation.bucket, scratch.store.bucket);
        assert_eq!(Path::new(&obligation.work_dir), layout.work);
        assert!(obligation.pid.is_none());
        assert!(obligation.operator_token.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reap_refuses_a_mismatched_operation_or_grant() {
        let root = std::env::temp_dir().join(format!("d1-reap-{}", crate::models::new_id()));
        let artifact = grant(vec![]);
        let scratch = scratch_grant("scratch");
        let runtime = ScratchRuntime::with_budget("/bin/true", &root, 25_000);
        let layout = Layout::new("op", &artifact, &scratch, &runtime).unwrap();
        prepare_work_dir(&layout, &scratch, &runtime).unwrap();
        let path = layout.work.join("obligation.json");
        let mut obligation: Obligation =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();

        obligation.operation_id = "other".into();
        write_obligation(&layout, &obligation).unwrap();
        let error = reap_obligation("op", &artifact, &scratch, &root)
            .await
            .expect_err("wrong operation");
        assert!(matches!(error, D1VerifyError::Cleanup(_)));

        obligation.operation_id = "op".into();
        obligation.scratch_prefix = "other/d1-verify/op".into();
        write_obligation(&layout, &obligation).unwrap();
        let error = reap_obligation("op", &artifact, &scratch, &root)
            .await
            .expect_err("wrong prefix");
        assert!(matches!(error, D1VerifyError::Cleanup(_)));
        assert!(layout.work.exists(), "a refused reap deletes nothing");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn no_obligation_reap_accepts_empty_and_refuses_a_sentinel() {
        let (endpoint, objects) = crate::testutil::spawn_stateful_s3_stub().await;
        let store = transfer::Store::new(endpoint, "noite", "us-east-1");
        let keys = transfer::Keys {
            access_key_id: "key".into(),
            secret_access_key: "secret".into(),
            session_token: None,
        };
        let artifact = ArtifactGrant {
            store: store.clone(),
            keys: keys.clone(),
            prefix: "artifacts".into(),
            fleet_prefix: String::new(),
            objects: Vec::new(),
        };
        let scratch = ScratchGrant {
            store: store.clone(),
            keys: keys.clone(),
            prefix: "scratch".into(),
        };
        let root = std::env::temp_dir().join(format!("d1-noob-{}", crate::models::new_id()));
        std::fs::create_dir_all(&root).unwrap();

        // Fresh grant: the derived prefix is empty, so the probe succeeds.
        reap_obligation("op", &artifact, &scratch, &root)
            .await
            .expect("empty fresh prefix");

        // A surviving object with no obligation is stale/foreign state: the
        // reap refuses before deleting anything, including the work dir.
        let sentinel = "scratch/d1-verify/op/cells/sentinel/own.json".to_string();
        objects
            .lock()
            .unwrap()
            .insert(sentinel.clone(), "sentinel".into());
        std::fs::create_dir_all(root.join("d1-verify/op")).unwrap();
        let error = reap_obligation("op", &artifact, &scratch, &root)
            .await
            .expect_err("sentinel refused");
        assert!(matches!(error, D1VerifyError::Cleanup(_)));
        assert!(objects.lock().unwrap().contains_key(&sentinel));
        assert!(root.join("d1-verify/op").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn obligated_reap_stops_the_persisted_pid_before_sweeping_strays() {
        use std::sync::Mutex;
        use tokio::io::AsyncWriteExt as _;

        let (endpoint, objects) = crate::testutil::spawn_stateful_s3_stub().await;
        let store = transfer::Store::new(endpoint, "noite", "us-east-1");
        let keys = transfer::Keys {
            access_key_id: "key".into(),
            secret_access_key: "secret".into(),
            session_token: None,
        };
        let artifact = ArtifactGrant {
            store: store.clone(),
            keys: keys.clone(),
            prefix: "artifacts".into(),
            fleet_prefix: String::new(),
            objects: Vec::new(),
        };
        let scratch = ScratchGrant {
            store: store.clone(),
            keys: keys.clone(),
            prefix: "scratch".into(),
        };
        let root = std::env::temp_dir().join(format!("d1-order-{}", crate::models::new_id()));
        let runtime = ScratchRuntime::with_budget("/bin/true", &root, 25_000);
        let layout = Layout::new("op", &artifact, &scratch, &runtime).unwrap();
        std::fs::create_dir_all(&layout.work).unwrap();
        let prefix = "scratch/d1-verify/op";

        // A fake operator API proves the graceful attempt happened. It kills
        // the persisted pid so wait_or_kill returns promptly, then signals
        // the graceful event the ordering assertion below waits on.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let internal = listener.local_addr().unwrap().port();
        let (graceful_tx, graceful_rx) = tokio::sync::oneshot::channel();
        let pid_slot: std::sync::Arc<Mutex<Option<u32>>> = Default::default();
        let server = {
            let pid_slot = pid_slot.clone();
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 2048];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                if let Some(pid) = *pid_slot.lock().unwrap() {
                    sigterm(pid);
                }
                let _ = graceful_tx.send(Instant::now());
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await;
            })
        };

        // Both processes carry this runner's scoped node tag: the sweep
        // must find them, while a sibling runner's same-prefix nodes stay
        // untouched (see the stray-scope regression test below).
        let tag = scratch_node_tag(&layout.work, "op");
        let mut persisted = Command::new("tail");
        persisted.arg("-f").arg("/dev/null");
        persisted.arg0(tag.clone());
        persisted.kill_on_drop(true);
        let persisted_child = persisted.spawn().unwrap();
        let persisted_pid = persisted_child.id().unwrap();
        *pid_slot.lock().unwrap() = Some(persisted_pid);
        tokio::spawn(async move {
            let mut child = persisted_child;
            let _ = child.wait().await;
        });

        let mut stray = Command::new("tail");
        stray.arg("-f").arg("/dev/null");
        stray.arg0(tag);
        stray.kill_on_drop(true);
        let stray_child = stray.spawn().unwrap();
        let (stray_tx, stray_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut child = stray_child;
            let _ = child.wait().await;
            let _ = stray_tx.send(Instant::now());
        });

        write_obligation(
            &layout,
            &Obligation {
                operation_id: "op".into(),
                scratch_prefix: prefix.into(),
                artifact_prefix: "artifacts".into(),
                endpoint: store.endpoint.clone(),
                bucket: store.bucket.clone(),
                work_dir: layout.work.to_string_lossy().into_owned(),
                ingress: 0,
                internal,
                operator_token: "token".into(),
                pid: Some(persisted_pid),
                stop_budget_ms: 25_000,
            },
        )
        .unwrap();
        reap_obligation("op", &artifact, &scratch, &root)
            .await
            .expect("obligated reap");
        // Hang guards only, not timing assertions: reap already returned, so
        // the production deadlines (the 2 s Preserve POST timeout and the
        // stop-budget kill inside reap_obligation) have all elapsed. A loaded
        // box can stall this runtime's tasks for seconds, so these bounds
        // only stop a broken rendezvous from hanging the suite.
        let graceful = tokio::time::timeout(Duration::from_secs(60), graceful_rx)
            .await
            .expect("graceful attempt hung: reap never POSTed the Preserve shutdown")
            .expect("graceful attempt dropped");
        tokio::time::timeout(Duration::from_secs(60), server)
            .await
            .expect("fake operator hung after the graceful attempt")
            .expect("server task panicked");
        let gone = tokio::time::timeout(Duration::from_secs(60), stray_rx)
            .await
            .expect("stray sweep hung: the sweep SIGKILLs strays before reap returns")
            .expect("stray reaped");
        assert!(
            graceful <= gone,
            "graceful Preserve must be attempted before the stray sweep"
        );
        assert!(objects.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The stray sweep kills only this runner's own nodes: a sibling's
    /// `d1verify` process for the same op id but a different work dir
    /// (different instance token) survives, while the own-token stray dies.
    #[cfg(unix)]
    #[tokio::test]
    async fn stray_sweep_spares_a_sibling_runners_nodes() {
        let root = std::env::temp_dir().join(format!("d1-scope-{}", crate::models::new_id()));
        let sibling = root.join("sibling");
        let own_tag = scratch_node_tag(&root.join("d1-verify/op"), "op");
        let sibling_tag = scratch_node_tag(&sibling.join("d1-verify/op"), "op");
        assert_ne!(own_tag, sibling_tag, "distinct work dirs scope distinctly");

        let spawn_tagged = |tag: &str| {
            let mut cmd = Command::new("tail");
            cmd.arg("-f").arg("/dev/null");
            cmd.arg0(tag);
            cmd.kill_on_drop(true);
            cmd.spawn().unwrap()
        };
        let mut own = spawn_tagged(&own_tag);
        let mut foreign = spawn_tagged(&sibling_tag);
        let foreign_pid = foreign.id().unwrap();

        kill_stray_scratch_nodes(&own_tag).await;

        // `wait` reaps the SIGKILLed child: a dead-but-unreaped pid still
        // owns its /proc entry, so existence alone cannot prove survival.
        tokio::time::timeout(Duration::from_secs(10), own.wait())
            .await
            .expect("the own-token stray must die in the sweep")
            .expect("reap the swept stray");
        assert!(
            Path::new(&format!("/proc/{foreign_pid}")).exists(),
            "a sibling runner's same-op node must survive our sweep"
        );
        let _ = foreign.kill().await;
        let _ = foreign.wait().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_refuses_a_symlinked_operation_directory() {
        let root = std::env::temp_dir().join(format!("d1-link-{}", crate::models::new_id()));
        std::fs::create_dir_all(root.join("d1-verify/op")).unwrap();
        std::fs::create_dir_all(root.join("d1-verify/other")).unwrap();
        std::fs::remove_dir_all(root.join("d1-verify/op")).unwrap();
        std::os::unix::fs::symlink(root.join("d1-verify/other"), root.join("d1-verify/op"))
            .unwrap();
        let error = remove_work_dir(&root, &root.join("d1-verify/op"), "op")
            .expect_err("symlink must be refused");
        assert!(matches!(error, D1VerifyError::Cleanup(_)));
        assert!(root.join("d1-verify/other").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn endpoint_userinfo_and_root_artifacts_are_refused() {
        let bad = transfer::Store::new("http://user:pass@127.0.0.1:1", "b", "r");
        let keys = transfer::Keys {
            access_key_id: "a".into(),
            secret_access_key: "b".into(),
            session_token: None,
        };
        assert!(bucket_for(&bad, &keys).is_err());

        let mut artifact = grant(vec![]);
        artifact.prefix = String::new();
        let scratch = ScratchGrant {
            store: artifact.store.clone(),
            keys: artifact.keys.clone(),
            prefix: "scratch".into(),
        };
        let runtime = ScratchRuntime::with_budget("/bin/true", std::env::temp_dir(), 25_000);
        assert!(Layout::new("op", &artifact, &scratch, &runtime).is_err());

        // reap_obligation must reject userinfo before any list/network call.
        let bad_scratch = ScratchGrant {
            store: bad.clone(),
            keys: keys.clone(),
            prefix: "scratch".into(),
        };
        let good_artifact = grant(vec![]);
        let root = std::env::temp_dir().join(format!("d1-userinfo-{}", crate::models::new_id()));
        let error = reap_obligation("op", &good_artifact, &bad_scratch, &root)
            .await
            .expect_err("userinfo rejected before network");
        assert!(matches!(error, D1VerifyError::Internal(_)));
    }

    #[test]
    fn scratch_prefix_is_derived_from_the_operation_not_the_artifact() {
        let layout = Layout::new(
            "op-1",
            &ArtifactGrant {
                prefix: "artifacts/".into(),
                fleet_prefix: "fleets/app/".into(),
                ..grant(vec![])
            },
            &ScratchGrant {
                store: transfer::Store::new("http://127.0.0.1:1", "b", "r"),
                keys: transfer::Keys {
                    access_key_id: "a".into(),
                    secret_access_key: "b".into(),
                    session_token: None,
                },
                prefix: "scratch".into(),
            },
            &ScratchRuntime::with_budget("/bin/true", std::env::temp_dir(), 25_000),
        )
        .unwrap();
        assert_eq!(layout.scratch_prefix, "scratch/d1-verify/op-1");
        assert_eq!(layout.work, std::env::temp_dir().join("d1-verify/op-1"));
    }

    #[test]
    fn owner_record_must_be_blank_at_the_manifest_epoch() {
        let good: OwnerWire = serde_json::from_slice(br#"{"node":"","epoch":7}"#).unwrap();
        assert_eq!(good.epoch, 7);
        assert!(good.node.is_empty());
        // Unknown fields are a tampered record, not a superset to ignore.
        assert!(
            serde_json::from_slice::<OwnerWire>(br#"{"node":"","epoch":7,"extra":true}"#).is_err()
        );
    }

    struct SeededCell {
        cell: String,
        node: String,
        epoch: u64,
        /// Every object under `<prefix>/cells/<cell>/`, owner already blanked.
        objects: Vec<(String, transfer::Fetched)>,
    }

    /// Generate one real D1 cell with the pinned Cello binary: deploy an
    /// inert project, insert the seeded row, certify the Preserve stop, then
    /// blank the owner record and return the exact bytes. Shared by every
    /// real-store fixture so the seed mechanics exist once.
    async fn seed_real_cell(
        store: &transfer::Store,
        keys: &transfer::Keys,
        cello_bin: &str,
        work_root: &Path,
        prefix: &str,
    ) -> SeededCell {
        let prefix = prefix.trim_end_matches('/');
        let decl = declaration(Some("DB"), "seed-db", "seed-db");
        let cell = decl.cell.clone();
        let grant = ScratchGrant {
            store: store.clone(),
            keys: keys.clone(),
            prefix: prefix.to_string(),
        };
        let runtime = ScratchRuntime::with_budget(cello_bin, work_root, 25_000);
        let layout = Layout {
            operation_id: "seed".into(),
            artifact_prefix: prefix.to_string(),
            work_root: work_root.to_path_buf(),
            work: work_root.join("d1-verify/seed"),
            project: work_root.join("d1-verify/seed/project"),
            state: work_root.join("d1-verify/seed/state"),
            spool: work_root.join("d1-verify/seed/spool"),
            scratch_prefix: prefix.to_string(),
        };
        prepare_work_dir(&layout, &grant, &runtime).unwrap();
        let plan = PlannedCell {
            cell: decl.cell.clone(),
            identity: decl.identity.clone(),
            declarations: vec![decl.clone()],
            epoch: 0,
            owner: PlannedObject {
                object: object("seed-owner", b""),
                relative: "own.json".into(),
            },
            ltx: Vec::new(),
            scratch_binding: "DB_0".into(),
            scratch_database: "seed-db".into(),
        };
        write_inert_project(&layout, std::slice::from_ref(&plan)).unwrap();
        deploy_inert(&layout, &grant, &runtime).await.unwrap();
        let mut node = ScratchNode::start(&layout, &grant, &runtime).await.unwrap();
        let env = cli_env(&grant, &layout.work, &node.operator_token);
        let env = as_env(&env);
        let project = layout.project.to_str().unwrap();
        let spec = bucket_spec(store, prefix);
        let output = exec::run_cmd_output(
            cello_bin,
            &[
                "d1",
                "execute",
                "seed-db",
                "--command",
                "CREATE TABLE seed (id INTEGER PRIMARY KEY, value TEXT);\
                 INSERT INTO seed (id, value) VALUES (1, 'seeded-row');",
                project,
                "--bucket",
                &spec,
                "--endpoint",
                &store.endpoint,
                "--region",
                &store.region,
            ],
            Some(&layout.work),
            &env,
            Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert!(
            output.status.success(),
            "seed execute: {}",
            tail(&output.stderr)
        );
        let readback = exec::run_cmd_output(
            cello_bin,
            &[
                "d1",
                "execute",
                "seed-db",
                "--command",
                "SELECT count(*) AS n FROM seed;",
                "--json",
                project,
                "--bucket",
                &spec,
                "--endpoint",
                &store.endpoint,
                "--region",
                &store.region,
            ],
            Some(&layout.work),
            &env,
            Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert!(
            readback.status.success(),
            "seed readback: {}",
            tail(&readback.stderr)
        );
        assert!(
            String::from_utf8_lossy(&readback.stdout).contains("\"n\":1"),
            "seed row exists before the stop: {:?}",
            String::from_utf8_lossy(&readback.stdout)
        );
        drain_certified(node.stop(25_000).await).expect("source Preserve stop");

        let cell_root = format!("{prefix}/cells/{cell}");
        let listed = transfer::list(store, keys, &format!("{cell_root}/"))
            .await
            .unwrap();
        assert!(!listed.is_empty(), "seeded cell has objects");
        assert!(
            listed.iter().any(|entry| entry.key.ends_with("/own.json")),
            "seeded cell has an owner record"
        );
        assert!(
            listed.iter().any(|entry| entry.key.contains("/ltx/")),
            "seeded cell has LTX"
        );
        let mut node_name = String::new();
        let mut epoch = 0_u64;
        let mut objects = Vec::with_capacity(listed.len());
        for entry in listed {
            let spool = transfer::spool_path(&layout.spool, "object");
            let mut fetched = transfer::fetch_to_file(store, keys, &entry.key, &spool)
                .await
                .unwrap();
            if entry.key.ends_with("/own.json") {
                let owner: OwnerWire =
                    serde_json::from_slice(&tokio::fs::read(&spool).await.unwrap()).unwrap();
                assert!(!owner.node.is_empty(), "seeded owner names the node");
                node_name = owner.node.clone();
                epoch = owner.epoch;
                let blank =
                    serde_json::to_vec(&serde_json::json!({"node": "", "epoch": epoch})).unwrap();
                let headers = vec![("content-type".to_string(), "application/json".to_string())];
                fetched = transfer::put_bytes(store, keys, &entry.key, &blank, &headers, &spool)
                    .await
                    .unwrap();
            }
            objects.push((entry.key, fetched));
            let _ = tokio::fs::remove_file(&spool).await;
        }
        SeededCell {
            cell,
            node: node_name,
            epoch,
            objects,
        }
    }

    /// Real pinned-Cello round trip. Ignored by default: it needs a live S3
    /// store and a 0.3.9 binary. Run with:
    ///
    /// ```text
    /// D1_VERIFY_CELLO_BIN=/path/to/cello \
    /// D1_VERIFY_S3_ENDPOINT=http://127.0.0.1:19000 \
    /// D1_VERIFY_S3_BUCKET=d1verify \
    /// D1_VERIFY_S3_ACCESS_KEY=... D1_VERIFY_S3_SECRET_KEY=... \
    /// cargo test -p noite-runner real_pinned_cello_scratch_round_trip -- --ignored --nocapture
    /// ```
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs a live S3 store and a pinned Cello binary"]
    async fn real_pinned_cello_scratch_round_trip() {
        let cello_bin = match std::env::var("D1_VERIFY_CELLO_BIN") {
            Ok(bin) => bin,
            Err(_) => {
                // CI provisions the pinned binary and store (the `rust` job),
                // so a missing binary there is a red gate, not a skip.
                if std::env::var("CI").is_ok() {
                    panic!(
                        "real pinned-Cello D1 gate needs the pinned binary and a live store: CI \
                         provisions them through D1_VERIFY_CELLO_BIN and D1_VERIFY_S3_*; \
                         refusing to skip the gate"
                    );
                }
                eprintln!(
                    "SKIP real pinned-Cello D1 gate: set D1_VERIFY_CELLO_BIN and D1_VERIFY_S3_*"
                );
                return;
            }
        };
        let endpoint = std::env::var("D1_VERIFY_S3_ENDPOINT").expect("D1_VERIFY_S3_ENDPOINT");
        let bucket_base = std::env::var("D1_VERIFY_S3_BUCKET").expect("D1_VERIFY_S3_BUCKET");
        let access = std::env::var("D1_VERIFY_S3_ACCESS_KEY").expect("access key");
        let secret = std::env::var("D1_VERIFY_S3_SECRET_KEY").expect("secret key");
        let region = std::env::var("D1_VERIFY_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
        let nonce = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        // One disposable bucket per run: the env value is only the base name,
        // so a repeat or a parallel run can never inherit another run's
        // objects, keys or half-deleted bucket.
        let bucket_name = format!("{bucket_base}-{nonce}");
        let store = transfer::Store::new(&endpoint, &bucket_name, &region);
        let keys = transfer::Keys {
            access_key_id: access.clone(),
            secret_access_key: secret.clone(),
            session_token: None,
        };

        // Dedicated bucket, created if missing. The operation prefixes below
        // are unique, so a shared test bucket is safe.
        ensure_bucket(&store, &keys).await;

        let source_prefix = format!("it/{nonce}/source");
        let target_prefix = format!("it/{nonce}/run");
        let root = std::env::temp_dir().join(format!("d1-verify-it-{nonce}"));
        std::fs::create_dir_all(&root).unwrap();
        let runtime = ScratchRuntime::with_budget(&cello_bin, &root, 25_000);
        let decl = declaration(Some("DB"), "seed-db", "seed-db");

        // The production one-operation grant, against the installed scoped
        // provider (the real RustFS admin API, not a fake): the importer
        // mints a child key for exactly the verifier's derived
        // `<base>/d1-verify/<operation>/` prefix, records the row before
        // use, and hands only that key to Cello.
        let mut cfg = config_for_tests();
        cfg.s3_endpoint = endpoint.clone();
        cfg.s3_endpoint_as_configured = endpoint.clone();
        cfg.s3_public_endpoint = endpoint.clone();
        cfg.s3_bucket = bucket_name.clone();
        cfg.aws_region = region.clone();
        cfg.aws_access_key_id = access.clone();
        cfg.aws_secret_access_key = secret.clone();
        let store_access = StoreAccess {
            endpoint: endpoint.clone(),
            identity_endpoint: endpoint.clone(),
            region: region.clone(),
            access_key: access.clone(),
            secret_key: secret.clone(),
        };
        cfg.credentials =
            Credentials::configure(ProviderSetting::Rustfs, &store_access, &bucket_name);
        assert_eq!(cfg.credentials.summary(), "scoped (rustfs)");
        // `release_transfer_scratch` resolves the minted row's store from the
        // scratch config, so the fixture configures the same dedicated store
        // the importer's operator config would.
        cfg.transfer_scratch = Some(TransferScratch {
            endpoint: endpoint.clone(),
            bucket: bucket_name.clone(),
            prefix: target_prefix.clone(),
            region: region.clone(),
        });
        let pool = mint_pool().await;
        let operation_scope = "transfer:seed-app:import-verify".to_string();
        let minted_prefix = format!("{target_prefix}/d1-verify/import-verify/");
        let child = transfer_scratch_credentials(
            &pool,
            &cfg,
            "seed-app",
            &operation_scope,
            &bucket_name,
            &minted_prefix,
        )
        .await
        .expect("mint the operation scratch key through the production path");
        assert_ne!(
            child.access_key, access,
            "the child grant is not the runner's root key"
        );
        let child_keys = transfer::Keys {
            access_key_id: child.access_key,
            secret_access_key: child.secret_key,
            session_token: child.session_token,
        };
        let row = crate::db::live_scoped_credential(&pool, &operation_scope)
            .await
            .expect("read the minted row")
            .expect("the key is recorded before it is used");
        assert_eq!(row.app_id, "seed-app");
        assert_eq!(row.prefix, minted_prefix);
        let target_scratch = ScratchGrant {
            store: store.clone(),
            keys: child_keys.clone(),
            prefix: target_prefix.clone(),
        };

        // Seed a real cell with the pinned Cello and take the exact bytes.
        let seeded = seed_real_cell(&store, &keys, &cello_bin, &root, &source_prefix).await;
        let cell = seeded.cell.clone();
        let epoch = seeded.epoch;
        let objects: Vec<VerifiedObject> = seeded
            .objects
            .iter()
            .map(|(key, fetched)| VerifiedObject {
                kind: if key.ends_with("/own.json") {
                    "owner".into()
                } else {
                    "cell".into()
                },
                key: key.clone(),
                size: fetched.size,
                sha256: fetched.sha256.clone(),
                headers: transfer::header_map(&fetched.headers),
            })
            .collect();
        let probe_dir = root.join("d1-verify/probe");
        std::fs::create_dir_all(&probe_dir).unwrap();

        let artifact = ArtifactGrant {
            store: store.clone(),
            keys: keys.clone(),
            prefix: source_prefix.clone(),
            fleet_prefix: String::new(),
            objects,
        };
        let inventory = D1Inventory {
            declarations: vec![
                decl.clone(),
                DeclaredD1 {
                    binding: Some("DB_ALIAS".into()),
                    database: "seed-db-alias".into(),
                    identity: decl.identity.clone(),
                    cell: cell.clone(),
                },
            ],
            cells: vec![D1CellState {
                cell: cell.clone(),
                epoch,
            }],
        };
        let result = verify_detached(VerifyD1Request {
            operation_id: "import-verify".into(),
            artifact: artifact.clone(),
            scratch: target_scratch.clone(),
            runtime: runtime.clone(),
            inventory: inventory.clone(),
        })
        .await
        .expect("verify detached D1");

        fn assert_seeded_alias_set(set: &D1VerificationSet) {
            assert_eq!(set.d1.len(), 2, "both alias declarations retained");
            for verified in &set.d1 {
                assert_eq!(verified.outcome, D1Outcome::Verified);
                let dump = verified.dump.as_ref().expect("dump report");
                assert_eq!(dump.integrity, "ok");
                assert_eq!(dump.tables, 1, "the seeded table survives");
                assert_eq!(dump.rows, 1, "the seeded row survives");
                // Pinned 0.3.9 dump text: this proves the seeded value, not
                // just a row count, survived restore -> export -> replay.
                let expected = b"CREATE TABLE seed (id INTEGER PRIMARY KEY, value TEXT);\nINSERT INTO \"seed\" (\"id\",\"value\") VALUES (1,'seeded-row');\n";
                assert_eq!(
                    dump.sha256,
                    transfer::sha256_hex(expected),
                    "the dumped SQL carries the seeded value"
                );
            }
            assert_eq!(set.d1[0].dump, set.d1[1].dump);
        }
        assert_seeded_alias_set(&result);

        // The import's production gate runs the same seeded fixture through
        // the authenticated non-versioned probe and detached verifier. This
        // is the path `service::transfer::import::install` calls, not a stub.
        let gate = crate::service::transfer::import_plan::verify_materialized_d1(
            "import-verify".into(),
            artifact.clone(),
            target_scratch.clone(),
            keys.clone(),
            runtime.clone(),
            inventory.clone(),
        )
        .await
        .expect("import D1 gate")
        .expect("a materialized inventory returns proof");
        assert_seeded_alias_set(&gate);
        let leftover = transfer::list(&store, &keys, &format!("{target_prefix}/"))
            .await
            .unwrap();
        assert!(leftover.is_empty(), "scratch prefix was reaped");
        assert!(
            !root.join("d1-verify/import-verify").exists(),
            "work dir was reaped"
        );

        // #455 scope guarantee against the store: the child key Cello just
        // ran with reaches only its own operation prefix. The parent of that
        // directory and the source artifact prefix are both refused.
        for prefix in [format!("{target_prefix}/"), format!("{source_prefix}/")] {
            let refused = transfer::list(&store, &child_keys, &prefix)
                .await
                .expect_err("the child key cannot list a sibling prefix");
            assert!(
                matches!(refused, transfer::TransferError::Store { status: 403, .. }),
                "list {prefix}: {refused:?}"
            );
        }
        let sibling = format!("{source_prefix}/intruder.txt");
        let spool = transfer::spool_path(&probe_dir, "intruder");
        let refused = transfer::put_bytes(&store, &child_keys, &sibling, b"x", &[], &spool)
            .await
            .expect_err("the child key cannot write a sibling prefix");
        assert!(
            matches!(refused, transfer::TransferError::Store { status: 403, .. }),
            "put {sibling}: {refused:?}"
        );

        // Success releases the operation key: the row is closed and the
        // store itself no longer honours the credentials.
        release_transfer_scratch(&pool, &cfg, &operation_scope)
            .await
            .expect("release the operation scratch key");
        assert!(
            crate::db::live_scoped_credential(&pool, &operation_scope)
                .await
                .expect("read the released row")
                .is_none(),
            "the recorded key is gone after release"
        );
        let spool = transfer::spool_path(&probe_dir, "revoked");
        let refused = transfer::put_bytes(
            &store,
            &child_keys,
            &format!("{minted_prefix}revoked.txt"),
            b"x",
            &[],
            &spool,
        )
        .await
        .expect_err("the revoked key no longer reaches its own prefix");
        assert!(
            matches!(refused, transfer::TransferError::Store { status: 403, .. }),
            "{refused:?}"
        );

        delete_scratch_prefix(&store, &keys, &source_prefix)
            .await
            .unwrap();
        // The bucket is per-run: deleting it proves the children, keys and
        // objects left nothing behind (S3 refuses a non-empty bucket).
        let (bucket, creds) = bucket_for(&store, &keys).unwrap();
        let action = bucket.delete_bucket(&creds);
        let url = action.sign(Duration::from_secs(60));
        let response = crate::host::s3::http_client()
            .delete(url)
            .send()
            .await
            .expect("delete bucket");
        assert!(
            response.status().is_success(),
            "delete bucket: {}",
            response.status()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    async fn ensure_bucket(store: &transfer::Store, keys: &transfer::Keys) {
        let (bucket, creds) = bucket_for(store, keys).unwrap();
        let action = bucket.create_bucket(&creds);
        let url = action.sign(Duration::from_secs(60));
        let response = crate::host::s3::http_client()
            .put(url)
            .body(action.body())
            .send()
            .await
            .expect("create bucket");
        assert!(
            response.status().is_success() || response.status() == reqwest::StatusCode::CONFLICT,
            "create bucket: {}",
            response.status()
        );
    }

    async fn remove_bucket(store: &transfer::Store, keys: &transfer::Keys) {
        let (bucket, creds) = bucket_for(store, keys).unwrap();
        let action = bucket.delete_bucket(&creds);
        let url = action.sign(Duration::from_secs(60));
        let response = crate::host::s3::http_client()
            .delete(url)
            .send()
            .await
            .expect("delete bucket");
        assert!(
            response.status().is_success(),
            "delete bucket: {}",
            response.status()
        );
    }

    async fn grant_token(pool: &sqlx::SqlitePool, project_id: &str, scopes: &[&str]) -> String {
        let token = crate::authority::mint_bearer();
        let now = crate::models::now_iso();
        let principal = format!("agent-{}", crate::models::new_id());
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES (?, 'agent', ?)")
            .bind(&principal)
            .bind(&now)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, project_id, created_at) \
             VALUES (?, ?, ?, ?, 'project', ?, ?)",
        )
        .bind(format!("grant-{}", crate::models::new_id()))
        .bind(&principal)
        .bind(crate::authority::bearer_digest(&token))
        .bind(serde_json::to_string(scopes).unwrap())
        .bind(project_id)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
        token
    }

    async fn post_bearer(
        h: &Harness,
        path: &str,
        token: &str,
        body: serde_json::Value,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt as _;
        let request = Request::post(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = h.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// The importer's stable scratch scope id, mirrored from
    /// `service::transfer_import::d1_operation_id` so this fixture can mint
    /// (and later probe) the exact key the production gate mints for itself.
    fn fixture_operation_id(project_id: &str, key: &str) -> String {
        let mut input = Vec::new();
        input.extend_from_slice(b"noite-transfer-d1\0");
        input.extend_from_slice(project_id.as_bytes());
        input.push(0);
        input.extend_from_slice(key.as_bytes());
        format!("d1-{}", &transfer::sha256_hex(&input)[..32])
    }

    /// One full materialized import against the real store and the pinned
    /// Cello binary: production claim/install/complete, a same-key replay,
    /// and the released scoped child key's effective revocation.
    ///
    /// The artifact is deterministic: the source cell is generated by the
    /// real pinned Cello, but the manifest/receipt are packaged here instead
    /// of by `service::transfer::export`. A real export needs a certified
    /// (quiesced) fence, and the fixture must not insert a fake quiesced row,
    /// so the export path is deliberately not exercised and is labelled so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs a live S3 store, the scoped provider and a pinned Cello binary"]
    async fn real_import_installs_materialized_d1_and_replays() {
        let Ok(cello_bin) = std::env::var("D1_VERIFY_CELLO_BIN") else {
            if std::env::var("CI").is_ok() {
                panic!(
                    "the materialized import gate needs the pinned binary and a live store: CI \
                     provisions them through D1_VERIFY_CELLO_BIN and D1_VERIFY_S3_*; refusing to \
                     skip the gate"
                );
            }
            eprintln!("SKIP materialized import gate: set D1_VERIFY_CELLO_BIN and D1_VERIFY_S3_*");
            return;
        };
        let endpoint = std::env::var("D1_VERIFY_S3_ENDPOINT").expect("D1_VERIFY_S3_ENDPOINT");
        let base_bucket = std::env::var("D1_VERIFY_S3_BUCKET").expect("D1_VERIFY_S3_BUCKET");
        let access = std::env::var("D1_VERIFY_S3_ACCESS_KEY").expect("access key");
        let secret = std::env::var("D1_VERIFY_S3_SECRET_KEY").expect("secret key");
        let region = std::env::var("D1_VERIFY_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
        let nonce = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dest_bucket = format!("{base_bucket}-imp-dest-{nonce}");
        let artifact_bucket = format!("{base_bucket}-imp-art-{nonce}");
        let scratch_bucket = format!("{base_bucket}-imp-scratch-{nonce}");
        let keys = transfer::Keys {
            access_key_id: access.clone(),
            secret_access_key: secret.clone(),
            session_token: None,
        };
        let dest_store = transfer::Store::new(&endpoint, &dest_bucket, &region);
        let artifact_store = transfer::Store::new(&endpoint, &artifact_bucket, &region);
        let scratch_store = transfer::Store::new(&endpoint, &scratch_bucket, &region);
        for store in [&dest_store, &artifact_store, &scratch_store] {
            ensure_bucket(store, &keys).await;
        }

        let artifact_root = format!("artifacts/{nonce}");
        let fleet_prefix = "fleets/shop/";
        let root = std::env::temp_dir().join(format!("d1-import-it-{nonce}"));
        std::fs::create_dir_all(&root).unwrap();
        let fixture_dir = root.join("d1-verify/fixture");
        std::fs::create_dir_all(&fixture_dir).unwrap();

        // The source cell bytes are produced by the pinned Cello itself, in
        // the artifact store at the exact artifact keys an export writes.
        let seed_prefix = format!("{artifact_root}/{fleet_prefix}");
        let seeded = seed_real_cell(&artifact_store, &keys, &cello_bin, &root, &seed_prefix).await;
        let cell = seeded.cell.clone();
        let cell_node = seeded.node.clone();
        let epoch = seeded.epoch;
        let mut objects: Vec<ObjectEntry> = seeded
            .objects
            .iter()
            .map(|(key, fetched)| ObjectEntry {
                kind: if key.ends_with("/own.json") {
                    "owner".into()
                } else {
                    "cell".into()
                },
                source_key: Some(
                    key.strip_prefix(&format!("{artifact_root}/"))
                        .unwrap()
                        .to_string(),
                ),
                key: key.clone(),
                size: fetched.size,
                sha256: fetched.sha256.clone(),
                headers: transfer::header_map(&fetched.headers),
            })
            .collect();
        objects.sort_by(|a, b| a.key.cmp(&b.key));
        // The destination runner: the real store, the installed scoped
        // provider, a dedicated scratch bucket, and the pinned Cello binary.
        let ep = endpoint.clone();
        let ep2 = endpoint.clone();
        let dest_bucket_c = dest_bucket.clone();
        let scratch_bucket_c = scratch_bucket.clone();
        let access_c = access.clone();
        let secret_c = secret.clone();
        let region_c = region.clone();
        let cello_c = cello_bin.clone();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_c = observed.clone();
        let h = Harness::with_config(move |cfg| {
            cfg.s3_endpoint = ep.clone();
            cfg.s3_endpoint_as_configured = ep.clone();
            cfg.s3_public_endpoint = ep.clone();
            cfg.s3_bucket = dest_bucket_c.clone();
            cfg.aws_access_key_id = access_c.clone();
            cfg.aws_secret_access_key = secret_c.clone();
            cfg.aws_region = region_c.clone();
            let inner = match Credentials::configure(
                ProviderSetting::Rustfs,
                &StoreAccess {
                    endpoint: ep2.clone(),
                    identity_endpoint: ep2,
                    region: region_c.clone(),
                    access_key: access_c,
                    secret_key: secret_c,
                },
                &dest_bucket_c,
            ) {
                Credentials::Scoped(provider) => provider,
                _ => panic!("the fixture needs the installed scoped provider"),
            };
            cfg.credentials = Credentials::Scoped(Arc::new(ObservingProvider {
                inner,
                mints: observed_c,
            }));
            cfg.transfer_scratch = Some(TransferScratch {
                endpoint: ep,
                bucket: scratch_bucket_c,
                prefix: "scratch".into(),
                region: region_c,
            });
            cfg.cello_bin = cello_c;
        })
        .await;
        let dest = h.seed_app("shop").await;
        crate::db::set_project_state(&h.state.pool, &dest.id, "held", "test")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO project_write_embargo \
             (app_id, kind, generation, operation_key, phase, created_at, updated_at) \
             VALUES (?, 'transfer_destination', 'gen-import-1', 'import-1', 'quarantine', 't', 't')",
        )
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .expect("seed destination embargo");

        let secrets = SecretsView {
            exported: false,
            reset_required: true,
            names: Vec::new(),
        };
        let head = ProjectHead {
            id: format!("source-{nonce}"),
            slug: "shop".into(),
            name: "shop".into(),
            subdomain: "shop.localhost".into(),
            state: "held".into(),
            last_deploy_sha: None,
            updated_at: crate::models::now_iso(),
        };
        let doc = ProjectDoc {
            format: PROJECT_FORMAT.into(),
            exported_at: crate::models::now_iso(),
            project: head.clone(),
            limits: crate::service::limits::get(&h.state, &dest.id)
                .await
                .unwrap(),
            env: Vec::new(),
            secrets: secrets.clone(),
        };
        let spool = transfer::spool_path(&fixture_dir, "fixture");
        let project_key = destination_key(&artifact_root, "project.json");
        let project_bytes = serde_json::to_vec_pretty(&doc).unwrap();
        let project_headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-amz-meta-noite-kind".to_string(), "project".to_string()),
        ];
        let project_fetched = transfer::put_bytes(
            &artifact_store,
            &keys,
            &project_key,
            &project_bytes,
            &project_headers,
            &spool,
        )
        .await
        .unwrap();
        objects.push(ObjectEntry {
            kind: "project".into(),
            source_key: None,
            key: project_key,
            size: project_fetched.size,
            sha256: project_fetched.sha256,
            headers: transfer::header_map(&project_fetched.headers),
        });
        objects.sort_by(|a, b| a.key.cmp(&b.key));

        let d1 = vec![D1View {
            binding: Some("DB".into()),
            database: "seed-db".into(),
            identity: "seed-db".into(),
            cell: cell.clone(),
            key_prefix: format!("{artifact_root}/{fleet_prefix}cells/{cell}"),
            verification: "required_at_import".into(),
        }];
        let cells = vec![CellView {
            cell: cell.clone(),
            node: cell_node.clone(),
            epoch,
        }];
        let git = GitView {
            state: "empty".into(),
            key: None,
            head: None,
            refs: BTreeMap::new(),
            size: None,
            sha256: None,
        };
        let destination = DestinationView {
            endpoint: endpoint.clone(),
            bucket: artifact_bucket.clone(),
            prefix: artifact_root.clone(),
        };
        let counts = Counts {
            objects: objects.len() as u64,
            bytes: objects.iter().map(|entry| entry.size).sum(),
        };
        let manifest = Manifest {
            format: MANIFEST_FORMAT.into(),
            operation_key: "source-export-1".into(),
            fence_id: "fixture-fence-1".into(),
            created_at: crate::models::now_iso(),
            source: SourceView {
                endpoint: endpoint.clone(),
                bucket: artifact_bucket.clone(),
                fleet_prefix: fleet_prefix.to_string(),
            },
            destination: destination.clone(),
            project: head.clone(),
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
            counts,
            excluded: EXCLUDED.iter().map(|caveat| caveat.to_string()).collect(),
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let manifest_key = destination_key(&artifact_root, "manifest.json");
        let manifest_headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-amz-meta-noite-kind".to_string(), "manifest".to_string()),
        ];
        transfer::put_bytes(
            &artifact_store,
            &keys,
            &manifest_key,
            &manifest_bytes,
            &manifest_headers,
            &spool,
        )
        .await
        .unwrap();
        let receipt = ExportReceipt {
            operation_key: "source-export-1".into(),
            project_id: head.id.clone(),
            fence_id: "fixture-fence-1".into(),
            destination,
            manifest_key,
            manifest_sha256: transfer::sha256_hex(&manifest_bytes),
            manifest_size: manifest_bytes.len() as u64,
            objects: manifest.counts.objects,
            bytes: manifest.counts.bytes,
            cells,
            d1,
            git,
            secrets: secrets.clone(),
        };

        // The production import derives this scope/prefix and mints the
        // one-operation key itself; the delegating provider records that
        // actual mint so the fixture can probe the issued key below.
        let operation_id = fixture_operation_id(&dest.id, "import-1");
        let scope = format!("transfer:{}:{}", dest.id, operation_id);
        let scratch_prefix = format!("scratch/d1-verify/{operation_id}/");

        let body = serde_json::json!({
            "operationKey": "import-1",
            "receipt": serde_json::to_value(&receipt).unwrap(),
            "source": {
                "endpoint": endpoint.clone(),
                "bucket": artifact_bucket.clone(),
                "prefix": artifact_root.clone(),
                "accessKeyId": access.clone(),
                "secretAccessKey": secret.clone(),
                "region": region.clone(),
            }
        });
        let path = format!("/api/v1/projects/{}/transfer/import", dest.id);
        let token = grant_token(&h.state.pool, &dest.id, &["project:deploy"]).await;
        let (status, imported) = post_bearer(&h, &path, &token, body.clone()).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{imported}");
        assert_eq!(imported["state"], "held");
        assert_eq!(imported["projectId"], serde_json::json!(dest.id));
        assert_eq!(imported["sourceProjectId"], serde_json::json!(head.id));
        let installed_objects = manifest
            .objects
            .iter()
            .filter(|entry| {
                matches!(
                    entry.kind.as_str(),
                    "cell" | "owner" | "r2" | "kv-blob" | "kv-blob-v2"
                )
            })
            .count() as u64;
        let installed_bytes: u64 = manifest
            .objects
            .iter()
            .filter(|entry| {
                matches!(
                    entry.kind.as_str(),
                    "cell" | "owner" | "r2" | "kv-blob" | "kv-blob-v2"
                )
            })
            .map(|entry| entry.size)
            .sum();
        assert_eq!(imported["objects"], serde_json::json!(installed_objects));
        assert_eq!(imported["bytes"], serde_json::json!(installed_bytes));
        assert_eq!(imported["cells"].as_array().unwrap().len(), 1);
        assert_eq!(imported["d1"].as_array().unwrap().len(), 1);
        assert_eq!(imported["git"]["state"], "empty");
        assert!(imported["secretsRequired"].as_array().unwrap().is_empty());

        // Byte-identical install: every artifact object landed at the mapped
        // destination key with the same size, digest and preserved headers.
        let dest_prefix = fleet_prefix.to_string();
        let listed = transfer::list(&dest_store, &keys, &dest_prefix)
            .await
            .unwrap();
        let installed: BTreeMap<String, &transfer::Listed> = listed
            .iter()
            .map(|entry| (entry.key.clone(), entry))
            .collect();
        let installable: Vec<&ObjectEntry> = manifest
            .objects
            .iter()
            .filter(|entry| entry.kind != "project" && entry.kind != "git")
            .collect();
        assert_eq!(
            installed.len(),
            installable.len(),
            "no extra destination objects"
        );
        for entry in &installable {
            let tail = entry
                .source_key
                .as_deref()
                .unwrap()
                .strip_prefix(fleet_prefix)
                .unwrap();
            let dest_key = format!("{dest_prefix}{tail}");
            assert!(installed.contains_key(&dest_key), "missing {dest_key}");
            let art_spool = transfer::spool_path(&fixture_dir, "compare-art");
            let dst_spool = transfer::spool_path(&fixture_dir, "compare-dst");
            let _art = transfer::fetch_to_file(&artifact_store, &keys, &entry.key, &art_spool)
                .await
                .unwrap();
            let dst = transfer::fetch_to_file(&dest_store, &keys, &dest_key, &dst_spool)
                .await
                .unwrap();
            assert_eq!(dst.size, entry.size, "{dest_key} size");
            assert_eq!(dst.sha256, entry.sha256, "{dest_key} digest");
            assert_eq!(
                transfer::header_map(&dst.headers),
                entry.headers,
                "{dest_key} headers"
            );
            assert_eq!(
                tokio::fs::read(&art_spool).await.unwrap(),
                tokio::fs::read(&dst_spool).await.unwrap(),
                "{dest_key} bytes differ from the artifact"
            );
            let _ = tokio::fs::remove_file(&art_spool).await;
            let _ = tokio::fs::remove_file(&dst_spool).await;
        }

        // The claim completed with the receipt; the project never deployed,
        // activated or started a fleet.
        let row: (String, String) = sqlx::query_as(
            "SELECT status, receipt FROM transfer_import \
             WHERE project_id = ? AND operation_key = 'import-1'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(row.0, "completed");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&row.1).unwrap(),
            imported
        );
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &dest.id)
                .await
                .unwrap(),
            "held"
        );
        let deploys: i64 = sqlx::query_scalar("SELECT count(*) FROM deploy WHERE app_id = ?")
            .bind(&dest.id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
        assert_eq!(deploys, 0, "an import never deploys");
        assert_eq!(
            crate::db::get_app(&h.state.pool, &dest.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            crate::models::AppStatus::Provisioned
        );

        // Scratch is empty, the recorded key row is closed, and the retained
        // child key is effectively revoked: the store refuses its former
        // prefix. Principal-record deletion is deliberately not claimed.
        let leftover = transfer::list(&scratch_store, &keys, &scratch_prefix)
            .await
            .unwrap();
        assert!(leftover.is_empty(), "scratch prefix was reaped");
        assert!(crate::db::live_scoped_credential(&h.state.pool, &scope)
            .await
            .unwrap()
            .is_none());
        assert!(
            crate::db::scoped_credentials_for_prefix(&h.state.pool, &scratch_prefix)
                .await
                .unwrap()
                .is_empty()
        );
        // The delegating provider observed the real production mint for this
        // exact operation (not a fixture-issued key).
        let child_keys = {
            let observed = observed.lock().unwrap();
            let matching: Vec<&ObservedMint> = observed
                .iter()
                .filter(|mint| mint.bucket == scratch_bucket && mint.prefix == scratch_prefix)
                .collect();
            assert_eq!(matching.len(), 1, "one production scratch mint");
            assert_ne!(
                matching[0].access_key, access,
                "the child is not the root key"
            );
            transfer::Keys {
                access_key_id: matching[0].access_key.clone(),
                secret_access_key: matching[0].secret_key.clone(),
                session_token: matching[0].session_token.clone(),
            }
        };
        let probe_spool = transfer::spool_path(&fixture_dir, "revoked-probe");
        let refused = transfer::put_bytes(
            &scratch_store,
            &child_keys,
            &format!("{scratch_prefix}revoked-probe"),
            b"x",
            &[],
            &probe_spool,
        )
        .await
        .expect_err("a released key cannot write its former prefix");
        assert!(
            matches!(refused, transfer::TransferError::Store { status: 403, .. }),
            "{refused:?}"
        );

        // Same key + same body replays the stored receipt and writes nothing.
        let before = transfer::list(&dest_store, &keys, &dest_prefix)
            .await
            .unwrap();
        let before: Vec<String> = before.into_iter().map(|entry| entry.key).collect();
        let (status, replayed) = post_bearer(&h, &path, &token, body).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{replayed}");
        assert_eq!(replayed, imported, "the replayed receipt is identical");
        let after = transfer::list(&dest_store, &keys, &dest_prefix)
            .await
            .unwrap();
        let after: Vec<String> = after.into_iter().map(|entry| entry.key).collect();
        assert_eq!(before, after, "a replay writes no destination object");

        delete_scratch_prefix(&artifact_store, &keys, &artifact_root)
            .await
            .unwrap();
        delete_scratch_prefix(&dest_store, &keys, "fleets/shop")
            .await
            .unwrap();
        remove_bucket(&artifact_store, &keys).await;
        remove_bucket(&dest_store, &keys).await;
        remove_bucket(&scratch_store, &keys).await;
        h.finish().await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
