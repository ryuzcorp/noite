//! Operator transfer import (stack spec §7 per-app move).
//!
//! `POST /api/v1/projects/{id}/transfer/import` installs one project's portable
//! state from an artifact produced by the transfer exporter. It is a
//! project-scoped operation (`project:deploy` on the destination project);
//! the artifact store credentials are supplied explicitly in the request and
//! never default to this runner's own store.
//!
//! The destination contract:
//! - the project already exists with a live `project_write_embargo` in
//!   `quarantine`/`staging` for this exact `operationKey`; `held` and an empty
//!   table count are never proof that no writer ran;
//! - its edge state is `held`, and it is **empty**:
//!   no deployments, previews, env/sealed rows, domains, look tokens, D1
//!   snapshots/usage, tenant events, Void rows, or armed data intents, and no
//!   objects under the fleet or git prefixes;
//! - the artifact receipt is trusted input: the manifest is checked against
//!   its exact key/length/SHA-256 **before** parsing, and every object is
//!   spooled and verified (size, SHA-256, exact header set) before install;
//! - installation is a single resumable operation id
//!   (`transfer_import`, one row per destination + operationKey). A replay of
//!   a completed key returns its stored receipt; a different body is a 409;
//!   a stale `running` row is reclaimed and the previous run's partial
//!   destination state is cleared before a fresh install;
//! - objects are written with their preserved headers and read back verified;
//!   git history is imported through the runner's Git WAL from the verified
//!   bundle; D1 bytes ride in their cell objects; secret **names** are
//!   installed as name-only sealed rows (values never travel);
//! - on any failure the destination's fleet prefix and git state are cleared
//!   with verification, the claim is closed `failed`, and the project stays
//!   `held`. Nothing is ever activated: the owner activates and re-sets
//!   secrets afterwards. A clear that cannot be proven leaves the destination
//!   unresolved with its effect rows armed (`transfer_claim_unsettled`), the
//!   guarded delete stays closed, and there is no automatic resolution route.
//!   A failure on the pre-launch path requires an exact reset to
//!   `quarantine` and never falls back to a clear.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::config::{
    canonical_transfer_endpoint, endpoint_host_port, transfer_source_host_allowed,
    transfer_source_is_configured, Config,
};
use crate::db;
use crate::host::transfer::{self as storage, Fetched, Keys, Store};
use crate::host::transfer_d1::{
    self, ArtifactGrant, D1CellState, D1Inventory, D1VerificationSet, D1VerifyError, DeclaredD1,
    ScratchGrant, ScratchRuntime, VerifiedObject,
};
use crate::host::{exec, s3};
use crate::models::{App, AppLimit, ProjectEdge};
use crate::service::env::name_valid;
use crate::service::limits;
use crate::service::project_lock;
use crate::service::transfer::{
    idem_key, normalize_prefix, CellView, D1View, ExportReceipt, GitView, ProjectDoc,
    MAX_OBJECT_KEY_BYTES,
};
use crate::service::transfer_artifact::{
    spool_verified_object, verify_transfer_artifact, ArtifactError, ArtifactLimits, ArtifactSource,
    ExpectedTransfer, VerifiedGit, VerifiedTransfer,
};
use crate::AppState;

/// Hard cap on one import request body. The receipt mirrors its manifest's
/// cells/D1/git/secrets and a large project can carry many cells; the
/// artifact itself is never in the body.
pub const MAX_IMPORT_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Spool root under the runner's work volume, like the exporter's: a D1 cell
/// set can be large and the container's `/tmp` is a small tmpfs.
const SPOOL_DIR: &str = "transfer";

/// A stale `running` row may be reclaimed after this lease (the same horizon
/// as the exporter). A live import finishes far inside it: the configured
/// deadline is capped at 3300 s.
const STALE_RUNNING_SECS: i64 = 3600;

/// An import spool directory older than this has no live owner: the import
/// deadline is capped below the stale-claim lease, and the mtime advances
/// with every spool file. The sweep runs on boot and before each import, so
/// a killed runner never accumulates `transfer/import-*` directories.
const ORPHAN_SPOOL_SECS: u64 = STALE_RUNNING_SECS as u64 + 300;

/// Extra free space the spool check keeps beyond the receipt's declared
/// artifact bytes (the manifest, project document, git scratch and filesystem
/// slack are not all counted in that total).
const SPOOL_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;

/// Where the artifact objects live and how to read them. Supplied in the
/// request, never inferred from this runner's own bucket.
#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportSource {
    /// Artifact store endpoint. Must be a bare origin: no userinfo, path,
    /// query or fragment.
    pub endpoint: String,
    pub bucket: String,
    /// Artifact root prefix (the exporter's destination prefix).
    #[serde(default)]
    pub prefix: Option<String>,
    /// Credentials scoped to the artifact root. Request-only; never logged,
    /// never stored in the receipt or an audit row.
    pub access_key_id: String,
    pub secret_access_key: String,
    #[serde(default)]
    pub session_token: Option<String>,
    /// S3 region for signing. Defaults to this runner's `AWS_REGION`.
    #[serde(default)]
    pub region: Option<String>,
}

#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportBody {
    /// Stable import identity (1..=128 bytes) for the destination project.
    /// A replay with the same key and body returns the stored receipt; a
    /// different body is a 409.
    pub operation_key: String,
    /// The exact receipt the export operation returned. The manifest and
    /// every object are verified against it.
    pub receipt: ExportReceipt,
    pub source: ImportSource,
}

/// What an import installed. The destination is still `held`; the caller
/// must re-set `secretsRequired` and deploy before activating it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImportReceipt {
    pub operation_key: String,
    /// Destination project id.
    pub project_id: String,
    /// Source project id carried by the artifact (the identity it was
    /// exported from; it need not still exist on this instance).
    pub source_project_id: String,
    /// The project slug both sides share (the fleet prefix is derived from it).
    pub source_slug: String,
    /// The source's certified fence id, recorded for the cutover journal.
    pub fence_id: String,
    pub manifest_sha256: String,
    pub manifest_size: u64,
    /// SHA-256 of the project document that produced the metadata rows.
    pub project_sha256: String,
    /// Every installed object except the manifest and the git bundle.
    pub objects: u64,
    pub bytes: u64,
    pub cells: Vec<CellView>,
    pub d1: Vec<D1View>,
    pub git: GitView,
    /// Secret names installed as name-only rows; the owner must re-set each
    /// value before the project can deploy.
    pub secrets_required: Vec<String>,
    /// Plaintext operator env names installed from the project document.
    pub env: Vec<String>,
    /// Always `held`: an import never activates the project.
    pub state: String,
    pub warnings: Vec<String>,
}

/// Operator request to close a stuck import claim before the stale lease.
#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AbandonBody {
    /// The `operationKey` of the running import claim.
    pub operation_key: String,
}

/// Result of abandoning a stuck claim. The operation key is closed `failed`
/// and its embargo becomes `aborted`: the project stays `held` and must be
/// deleted through the guarded delete exit before reuse. A fresh key cannot
/// import into an aborted destination.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AbandonReceipt {
    pub operation_key: String,
    pub project_id: String,
    pub status: String,
}

/// Everything the destination must be empty of before a fresh import. The
/// labels/limits rows are metadata the import overwrites and are deliberately
/// not here; these are the rows a deployed or used project would carry.
const EMPTY_SQL: &[(&str, &str)] = &[
    (
        "deployments",
        "SELECT 1 FROM deploy WHERE app_id = ? LIMIT 1",
    ),
    (
        "builds",
        "SELECT 1 FROM project_build WHERE project_id = ? LIMIT 1",
    ),
    (
        "preview environments",
        "SELECT 1 FROM environment WHERE app_id = ? LIMIT 1",
    ),
    (
        "plaintext env",
        "SELECT 1 FROM app_env WHERE app_id = ? LIMIT 1",
    ),
    (
        "sealed env",
        "SELECT 1 FROM env_secret WHERE owner_kind = 'app' AND owner_id = ? LIMIT 1",
    ),
    (
        "domains",
        "SELECT 1 FROM app_domain WHERE app_id = ? LIMIT 1",
    ),
    (
        "look tokens",
        "SELECT 1 FROM look_tokens WHERE app_id = ? LIMIT 1",
    ),
    (
        "D1 snapshots",
        "SELECT 1 FROM d1_snapshot WHERE app_id = ? LIMIT 1",
    ),
    (
        "D1 usage",
        "SELECT 1 FROM d1_usage WHERE app_id = ? LIMIT 1",
    ),
    (
        "D1 usage attempts",
        "SELECT 1 FROM d1_usage_attempt WHERE app_id = ? LIMIT 1",
    ),
    (
        "armed data intents",
        "SELECT 1 FROM project_data_intent WHERE app_id = ? LIMIT 1",
    ),
    (
        "ingest keys",
        "SELECT 1 FROM app_ingest_key WHERE app_id = ? LIMIT 1",
    ),
    (
        "tenant events",
        "SELECT 1 FROM app_event WHERE app_id = ? LIMIT 1",
    ),
    (
        "user properties",
        "SELECT 1 FROM app_user_prop WHERE app_id = ? LIMIT 1",
    ),
    (
        "insights",
        "SELECT 1 FROM app_insight WHERE app_id = ? LIMIT 1",
    ),
    (
        "Void project state",
        "SELECT 1 FROM void_project WHERE app_id = ? LIMIT 1",
    ),
    (
        "Void cohost scripts",
        "SELECT 1 FROM void_cohost_hash WHERE app_id = ? LIMIT 1",
    ),
    (
        "an in-flight create",
        "SELECT 1 FROM project_create_pending WHERE project_id = ? LIMIT 1",
    ),
    (
        "an in-flight delete",
        "SELECT 1 FROM app_purge WHERE app_id = ? LIMIT 1",
    ),
];

/// The result of claiming (destination, operationKey).
enum Claim {
    /// This caller owns a fresh claim token (`started_at`).
    Run(String),
    /// A stale `running` row was reclaimed. The claim transaction proved the
    /// destination is held, empty, unfenced and has no newer claim, so the
    /// caller resumes without a blanket prefix clear.
    Resume(String),
    /// A durable scratch-cleanup settlement is pending for this key. This
    /// path only reaps owned scratch state; it never installs or deletes
    /// destination state.
    Cleanup,
    /// Another cleanup owns the destination; no new key may bypass it.
    CleanupPending,
    Replay(Box<ImportReceipt>),
    InProgress,
    Failed,
    Mismatch,
}

/// A refused claim. A destination refusal is a stable 409; SQL is an
/// internal error and never a false "empty".
enum ClaimError {
    NotHeld(String),
    Dirty(&'static str),
    Fenced,
    /// The destination was not created with a transfer write embargo; a held
    /// project alone is not proof that no writer ran.
    EmbargoMissing,
    /// The embargo belongs to another operation or a phase that cannot import.
    EmbargoRefused(String),
    /// The staging claim token/generation no longer owns the embargo.
    ClaimLost,
    /// A stale running row cannot prove its destination is still held and
    /// clean. Keep every byte; an operator decides, never a blanket delete.
    ResumeUnproven(String),
    Corrupt(String),
    Sql(sqlx::Error),
}

/// One typed import failure. `Bad`/`Conflict` map to 400/409 with a stable
/// code; everything else is a 500 and may carry local detail for the log.
#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("{message}")]
    Bad { code: &'static str, message: String },
    #[error("{message}")]
    Conflict { code: &'static str, message: String },
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    #[error(transparent)]
    Storage(#[from] storage::TransferError),
    /// The claim was reclaimed by another caller. The loser must not clean
    /// up: the winner owns the destination now.
    #[error("the import claim was reclaimed by another caller")]
    ClaimLost,
    /// Detached D1 bytes (or their scratch process) could not be confirmed
    /// removed. The operation is not closed: the one-operation key stays live
    /// and the claim becomes `cleanup`, so a retry or the sweep finishes the
    /// owned cleanup before anything is revoked.
    #[error("{message}")]
    CleanupPending { code: &'static str, message: String },
    #[error("{0}")]
    Internal(anyhow::Error),
}

impl Failure {
    fn bad(code: &'static str, message: impl Into<String>) -> Self {
        Self::Bad {
            code,
            message: message.into(),
        }
    }

    fn into_api(self) -> ApiError {
        match self {
            Self::Bad { code, message } => ApiError::bad(format!("{code}: {message}")),
            Self::Conflict { code, message } => ApiError::conflict_code(code, message),
            Self::ClaimLost => ApiError::conflict_code(
                "transfer_claim_lost",
                "the import finished after another caller reclaimed its claim; retry with a fresh operationKey",
            ),
            Self::CleanupPending { code, message } => ApiError::conflict_code(code, message),
            Self::Artifact(error) => {
                if error.is_store_failure() {
                    tracing::warn!(code = error.code(), error = %error, "import artifact store failure");
                    ApiError::internal_fixed("transfer artifact store failed")
                } else {
                    let detail = error.to_string();
                    ApiError::conflict_code(error.code(), detail)
                }
            }
            Self::Storage(error) => match &error {
                storage::TransferError::Store { .. }
                | storage::TransferError::Transport { .. }
                | storage::TransferError::Spool { .. }
                | storage::TransferError::Listing { .. } => {
                    tracing::warn!(code = error.code(), error = %error.message(), "import store failure");
                    ApiError::internal_fixed("transfer object store failed")
                }
                _ => ApiError::conflict_code(error.code(), error.message()),
            },
            Self::Internal(error) => {
                tracing::warn!(error = %format!("{error:#}"), "transfer import failed");
                ApiError::internal_fixed("runner could not complete the import")
            }
        }
    }
}

/// MCP/HTTP shared admission for one artifact import. The install runs in its
/// own task, so a dropped caller does not abort between S3 writes and the
/// metadata commit; the claim row makes a retry replay (or, after a crash, a
/// resume) possible.
pub async fn import(
    state: &AppState,
    access: &Access,
    project: &str,
    body: ImportBody,
) -> Result<ImportReceipt, ApiError> {
    let state = state.clone();
    let access = access.clone();
    let project = project.to_string();
    let handle = tokio::spawn(async move { import_inner(&state, &access, &project, body).await });
    match handle.await {
        Ok(result) => result,
        Err(error) => {
            tracing::warn!(error = %error, "transfer import task failed");
            Err(ApiError::internal_fixed(
                "runner could not complete the import",
            ))
        }
    }
}

async fn import_inner(
    state: &AppState,
    access: &Access,
    project: &str,
    body: ImportBody,
) -> Result<ImportReceipt, ApiError> {
    let resolved = {
        let trimmed = project.trim();
        match crate::api::farol_projects::resolve_project(&state.pool, trimmed).await {
            Ok(app) => Some(app),
            Err(ApiError::NotFound(_)) => None,
            Err(error) => return Err(error),
        }
    };
    let canonical = resolved
        .as_ref()
        .map(|app| app.id.as_str())
        .unwrap_or_else(|| project.trim());
    if !access.allows(Scope::ProjectDeploy, Some(canonical), None) {
        if auditable_own_project(access, canonical) {
            audit(state, access, canonical, "denied").await;
        }
        return Err(ApiError::forbidden(
            "grant does not allow deploying to this project",
        ));
    }
    let app = resolved.ok_or_else(|| ApiError::not_found("project not found"))?;
    // An import is a move *between* identities. Copying a project onto
    // itself would read its live store as an artifact and is never intended.
    if body.receipt.project_id == app.id {
        audit(state, access, &app.id, "denied").await;
        return Err(ApiError::conflict_code(
            "transfer_import_same_project",
            "the receipt names this destination project as its source; an import never targets itself",
        ));
    }
    let key = idem_key(&body.operation_key)?;
    let source = build_source(&state.config, &body.source)
        .await
        .map_err(Failure::into_api)?;
    if source_overlaps_destination(&state.config, &app, &source) {
        audit(state, access, &app.id, "denied").await;
        return Err(ApiError::bad(
            "the artifact source overlaps this runner's destination store; use the exporter's destination endpoint/bucket/prefix",
        ));
    }
    let expected = ExpectedTransfer {
        // The receipt's source identity is the artifact's authority. The
        // destination slug is what both projects must share, because the
        // fleet prefix the artifact carries is derived from it.
        project_id: body.receipt.project_id.clone(),
        project_slug: app.slug.clone(),
        operation_key: body.receipt.operation_key.clone(),
        fence_id: body.receipt.fence_id.clone(),
        receipt: body.receipt.clone(),
        limits: ArtifactLimits {
            max_objects: state.config.transfer_import.max_objects,
            max_bytes: state.config.transfer_import.max_bytes,
        },
        strict_inventory: false,
    };
    let hash = body_hash(&app.id, &source, &body.receipt);

    // Serialize with every other lifecycle operation on the destination. The
    // durable claim below is the cross-crash lock; this guard keeps a live
    // import and a competing import from interleaving in this process.
    let _lifecycle = project_lock::acquire(&app.id).await;

    let claim = claim(&state.pool, &app.id, &key, &access.principal_id, &hash).await;
    let (token, resume) = match claim {
        Ok(Claim::Run(token)) => (token, false),
        Ok(Claim::Resume(token)) => (token, true),
        Ok(Claim::Cleanup) => {
            return settle_cleanup_claim(state, access, &app, &key).await;
        }
        Ok(Claim::CleanupPending) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "transfer_d1_cleanup_pending",
                "an earlier detached D1 scratch cleanup still owns this destination; settle it before starting a new import",
            ));
        }
        Ok(Claim::Replay(receipt)) => {
            audit(state, access, &app.id, "ok").await;
            return Ok(*receipt);
        }
        Ok(Claim::InProgress) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "transfer_in_progress",
                "an import for this operationKey is still running",
            ));
        }
        Ok(Claim::Mismatch) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "idempotency_key_mismatch",
                "operationKey was already used for a different receipt or artifact source",
            ));
        }
        Ok(Claim::Failed) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "transfer_import_failed",
                "a previous import for this operationKey failed; retry its cleanup with /transfer/import/abandon, then delete the destination and create it again",
            ));
        }
        Err(ClaimError::NotHeld(state_name)) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "transfer_destination_not_held",
                format!(
                    "the destination project is {state_name:?}; an import requires it held (the instance branded 503 page)"
                ),
            ));
        }
        Err(ClaimError::Dirty(reason)) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "transfer_destination_not_empty",
                format!("the destination project is not empty: it has {reason}"),
            ));
        }
        Err(ClaimError::Fenced) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "transfer_destination_fenced",
                "the destination project has a live migration fence; an import lock is not a fence",
            ));
        }
        Err(ClaimError::EmbargoMissing) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "transfer_destination_embargo_missing",
                "the destination has no transfer write embargo; create it with writeEmbargo before importing",
            ));
        }
        Err(ClaimError::EmbargoRefused(detail)) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "transfer_destination_embargoed",
                format!("the destination write embargo refuses this import: {detail}"),
            ));
        }
        Err(ClaimError::ClaimLost) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "transfer_claim_lost",
                "the staging claim no longer owns this destination; nothing was imported",
            ));
        }
        Err(ClaimError::ResumeUnproven(detail)) => {
            audit(state, access, &app.id, "denied").await;
            return Err(ApiError::conflict_code("transfer_resume_unproven", detail));
        }
        Err(ClaimError::Corrupt(detail)) => {
            return Err(ApiError::internal(detail));
        }
        Err(ClaimError::Sql(error)) => {
            return Err(db_internal(error));
        }
    };

    // The claim transaction proved the destination is held, empty, unfenced
    // and has no newer claim. Everything below runs under the project
    // lifecycle lock, so the guard row read here is the attempt's exact
    // binding; a failure must either reset it (no effect was possible) or
    // carry it into a retryable abort.
    let embargo_row = crate::db::embargo::get(&state.pool, &app.id)
        .await
        .map_err(db_internal)?
        .ok_or_else(|| {
            ApiError::internal("the destination write embargo vanished after the claim")
        })?;
    let generation = embargo_row.generation.clone();

    // A crash can leave the exact scratch credential or lease before the
    // claim row becomes `cleanup`. Recover that as cleanup *before* any
    // storage re-check or install; a clean-looking resume must not re-key or
    // overwrite the operation the scratch owner still names.
    if scratch_obligation_owned(state, &app.id, &key).await? {
        if !mark_cleanup(&state.pool, &app.id, &key, &token).await {
            audit(state, access, &app.id, "failed").await;
            return Err(ApiError::internal(
                "a detached D1 scratch obligation is owned but its cleanup claim could not be recorded",
            ));
        }
        audit(state, access, &app.id, "failed").await;
        return Err(scratch_pending_error());
    }

    // A fresh claim also needs the object store to be clean; a resume checks
    // it without deleting anything. If it is not clean, keep every byte and
    // fail closed rather than blanket-clearing a prefix that a newer writer
    // may own.
    if resume {
        match destination_storage_dirty(state, &app).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                let terminal = fail_before_install(state, &app, &key, &token, &generation).await?;
                audit(state, access, &app.id, "failed").await;
                return Err(pre_install_error(
                    terminal,
                    ApiError::conflict_code(
                        "transfer_resume_unproven",
                        "a stale running claim cannot prove the destination prefix belongs to it; keeping the destination bytes",
                    ),
                ));
            }
            Err(error) => {
                let terminal = fail_before_install(state, &app, &key, &token, &generation).await?;
                audit(state, access, &app.id, "failed").await;
                return Err(pre_install_error(terminal, error.into_api()));
            }
        }
    } else {
        match destination_storage_dirty(state, &app).await {
            Ok(None) => {}
            Ok(Some(reason)) => {
                // No destination write was attempted. Reset the same
                // generation/operation binding to quarantine (or, if an old
                // effect is somehow armed, suspend a retryable abort), so the
                // same key may retry after the operator clears the prefix and
                // the guarded delete is never a dead end.
                let terminal = fail_before_install(state, &app, &key, &token, &generation).await?;
                audit(state, access, &app.id, "denied").await;
                return Err(pre_install_error(
                    terminal,
                    ApiError::conflict_code(
                        "transfer_destination_not_empty",
                        format!("the destination project is not empty: it has {reason}"),
                    ),
                ));
            }
            Err(error) => {
                let terminal = fail_before_install(state, &app, &key, &token, &generation).await?;
                audit(state, access, &app.id, "failed").await;
                return Err(pre_install_error(terminal, error.into_api()));
            }
        }
    }

    // A killed runner leaves its spool behind (no `Drop` runs). Sweep stale
    // directories before adding another one; the boot path runs the same
    // sweep so they are reaped even when no import follows.
    sweep_orphaned_spools(&state.config).await;
    let spool_root = exec::work_root(&state.config).join(SPOOL_DIR);
    if let Err(error) = tokio::fs::create_dir_all(&spool_root).await {
        let terminal = fail_before_install(state, &app, &key, &token, &generation).await?;
        audit(state, access, &app.id, "failed").await;
        return Err(pre_install_error(terminal, api_internal(error)));
    }
    if let Err(error) = ensure_spool_capacity(&spool_root, body.receipt.bytes) {
        let terminal = fail_before_install(state, &app, &key, &token, &generation).await?;
        audit(state, access, &app.id, "failed").await;
        return Err(pre_install_error(terminal, error.into_api()));
    }
    let spool = spool_root.join(format!("import-{}-{}", app.slug, crate::models::new_id()));
    if let Err(error) = tokio::fs::create_dir_all(&spool).await {
        let terminal = fail_before_install(state, &app, &key, &token, &generation).await?;
        audit(state, access, &app.id, "failed").await;
        return Err(pre_install_error(terminal, api_internal(error)));
    }
    let deadline = Duration::from_secs(state.config.transfer_import.deadline_secs);
    let mut launched = false;
    let result = match tokio::time::timeout(
        deadline,
        install(
            state,
            &app,
            &source,
            &expected,
            &key,
            &spool,
            &generation,
            &token,
            &mut launched,
        ),
    )
    .await
    {
        // Completion is not cancellable: once the objects are installed, the
        // metadata commit runs outside the deadline so a late timeout can
        // never clear a receipt that committed.
        Ok(Ok(installed)) => finish_import(state, &app, &key, &token, installed).await,
        Ok(Err(error)) => Err(error),
        Err(_) => {
            tracing::warn!(
                deadline_secs = state.config.transfer_import.deadline_secs,
                "transfer import exceeded its deadline"
            );
            // The dropped install may have left a scratch node, prefix or
            // obligation; a cancellation cannot certify a drain, so this only
            // reaps resources — the import still fails and never settles.
            if reap_cancelled_d1(state, &app.id, &key, &source).await {
                Err(Failure::CleanupPending {
                    code: "transfer_d1_cleanup_pending",
                    message: "the import deadline left detached D1 scratch state; cleanup is \
                              pending and the one-operation key stays live"
                        .into(),
                })
            } else {
                Err(Failure::Conflict {
                    code: "transfer_import_timeout",
                    message: format!(
                        "the import exceeded its {} s deadline",
                        state.config.transfer_import.deadline_secs
                    ),
                })
            }
        }
    };
    let _ = tokio::fs::remove_dir_all(&spool).await;

    match result {
        Ok(receipt) => {
            audit(state, access, &app.id, "ok").await;
            Ok(receipt)
        }
        Err(Failure::ClaimLost) => {
            // Another caller owns the destination after a stale reclaim.
            // Cleaning here would delete its install, so only close ours.
            audit(state, access, &app.id, "failed").await;
            Err(Failure::ClaimLost.into_api())
        }
        Err(error @ Failure::CleanupPending { .. }) => {
            // Nothing was installed: the D1 gate runs before the first
            // destination write. Keep the claim resumable and the minted key
            // live so the same operation can finish the owned cleanup.
            if !mark_cleanup(&state.pool, &app.id, &key, &token).await {
                audit(state, access, &app.id, "failed").await;
                return Err(ApiError::internal(
                    "the detached D1 cleanup claim could not be recorded; the destination is unchanged",
                ));
            }
            audit(state, access, &app.id, "failed").await;
            Err(error.into_api())
        }
        Err(error) => {
            // A failure before the first destination launch resets the
            // binding; once anything was launched, the abort runs only over
            // fully acknowledged effects and otherwise reports the armed
            // rows without deleting anything. A detached D1 scratch
            // obligation still owns this key in either case: keep the
            // cleanup claim reachable and never let the destination abort
            // close the only route that can settle it.
            if scratch_obligation_owned(state, &app.id, &key).await? {
                if !mark_cleanup(&state.pool, &app.id, &key, &token).await {
                    audit(state, access, &app.id, "failed").await;
                    return Err(ApiError::internal(
                        "the detached D1 cleanup claim could not be recorded; the destination is unchanged",
                    ));
                }
                audit(state, access, &app.id, "failed").await;
                return Err(scratch_pending_error());
            }
            let terminal = if launched {
                settle_attempt(state, &app, &key, &generation, &token).await?
            } else {
                fail_before_install(state, &app, &key, &token, &generation).await?
            };
            audit(state, access, &app.id, "failed").await;
            Err(match terminal {
                Terminal::Settled => error.into_api(),
                Terminal::Unsettled(count) => unsettled_error(count),
                Terminal::Unresolved(reason) => unresolved_error(&reason),
                Terminal::ScratchOwned => scratch_pending_error(),
                Terminal::NotOwner => ApiError::conflict_code(
                    "transfer_claim_lost",
                    "the import claim no longer owns this destination; nothing was cleaned",
                ),
            })
        }
    }
}

/// How one terminal path ended.
#[derive(Debug)]
enum Terminal {
    /// No destination effect is possible: the same binding is back in
    /// `quarantine` (claim row deleted), or every effect was acknowledged,
    /// the abort cleared and the embargo reached `aborted`.
    Settled,
    /// One or more destination effects were launched without a definitive
    /// reply. Bytes are retained; no reclaim, abort or delete is authorized.
    Unsettled(i64),
    /// The abort could not be proven (clear, settlement or finish failed).
    /// The phase stays closed to reclaim and delete.
    Unresolved(String),
    /// A detached D1 scratch obligation (claim, lease or scoped credential)
    /// is still owned; only the same-key cleanup may settle it.
    ScratchOwned,
    /// Another attempt owns the row; this caller must not delete anything.
    NotOwner,
}

fn unsettled_error(count: i64) -> ApiError {
    ApiError::conflict_code(
        "transfer_claim_unsettled",
        format!(
            "{count} staging effect(s) still have an unknown outcome; no reclaim, abort or delete is authorized and a lost acknowledgement is never treated as settled"
        ),
    )
}

fn scratch_pending_error() -> ApiError {
    ApiError::conflict_code(
        "transfer_d1_cleanup_pending",
        "a detached D1 scratch obligation is still owned; retry the same operationKey's /transfer/import cleanup; it cannot be reset, abandoned or deleted",
    )
}

fn unresolved_error(reason: &str) -> ApiError {
    ApiError::conflict_code(
        "transfer_claim_unsettled",
        format!(
            "{reason}; the destination bytes and every armed effect are retained. \
             No automatic reclaim, abort or delete is authorized: preserve the destination \
             and have an operator inspect the exact transfer attempt"
        ),
    )
}

/// Arm one destination effect immediately before its launch.
async fn arm_effect(
    state: &AppState,
    app: &App,
    generation: &str,
    claim_token: &str,
    effect: &str,
    operation: crate::db::intent::Operation,
) -> Result<crate::db::intent::Intent, Failure> {
    match crate::db::intent::arm_staging(
        &state.pool,
        &app.id,
        generation,
        claim_token,
        effect,
        operation,
    )
    .await
    {
        Ok(intent) => Ok(intent),
        Err(crate::db::intent::ArmError::ClaimLost) => Err(Failure::ClaimLost),
        Err(error) => Err(Failure::Internal(anyhow::anyhow!(
            "staging intent could not be armed: {error}"
        ))),
    }
}

/// Arm one cleanup effect immediately before its launch under the exact abort.
async fn arm_cleanup_effect(
    state: &AppState,
    app: &App,
    generation: &str,
    claim_token: &str,
    abort_token: &str,
    effect: &str,
    operation: crate::db::intent::Operation,
) -> Result<crate::db::intent::Intent, Failure> {
    match crate::db::intent::arm_cleanup(
        &state.pool,
        &app.id,
        generation,
        claim_token,
        abort_token,
        effect,
        operation,
    )
    .await
    {
        Ok(intent) => Ok(intent),
        Err(crate::db::intent::ArmError::ClaimLost) => Err(Failure::ClaimLost),
        Err(error) => Err(Failure::Internal(anyhow::anyhow!(
            "cleanup intent could not be armed: {error}"
        ))),
    }
}

/// Clear exactly the effect whose backend reply was a success.
async fn clear_effect(state: &AppState, intent: &crate::db::intent::Intent) -> Result<(), Failure> {
    crate::db::intent::clear(&state.pool, intent)
        .await
        .map_err(|error| {
            Failure::Internal(anyhow::anyhow!(
                "the acknowledged staging effect could not be settled: {error}"
            ))
        })
}

/// Map a pre-install failure. A reset means the same key may retry; any
/// armed effect or unproven abort keeps the destination closed.
fn pre_install_error(terminal: Terminal, original: ApiError) -> ApiError {
    match terminal {
        Terminal::Settled => original,
        Terminal::Unsettled(count) => unsettled_error(count),
        Terminal::Unresolved(reason) => unresolved_error(&reason),
        Terminal::ScratchOwned => scratch_pending_error(),
        Terminal::NotOwner => ApiError::conflict_code(
            "transfer_claim_lost",
            "the import claim no longer owns this destination; nothing was written",
        ),
    }
}

/// A failure happened before this attempt could write destination bytes.
///
/// The caller's path is the proof: `install` has not launched (its launch flag
/// stayed false) or this is a pre-install check that runs before the first
/// arm. The exact reset is the only action here. If it refuses, no destructive
/// clear is attempted: an armed effect is reported unsettled, and any other
/// mismatch is left for inspection.
async fn fail_before_install(
    state: &AppState,
    app: &App,
    key: &str,
    token: &str,
    generation: &str,
) -> Result<Terminal, ApiError> {
    // A detached D1 obligation is a cleanup, not a pre-effect reset: resetting
    // would delete the running claim and leave the lease/credential with no
    // owner. Move the exact running row to `cleanup` instead.
    if scratch_obligation_owned(state, &app.id, key).await? {
        if mark_cleanup(&state.pool, &app.id, key, token).await {
            return Ok(Terminal::ScratchOwned);
        }
        return Ok(Terminal::Unresolved(
            "a detached D1 scratch obligation is owned but the claim could not be moved to cleanup"
                .into(),
        ));
    }
    let reset = crate::db::embargo::reset_staging_without_intent(
        &state.pool,
        &app.id,
        generation,
        key,
        token,
    )
    .await
    .map_err(db_internal)?;
    if reset {
        return Ok(Terminal::Settled);
    }
    let unsettled = crate::db::intent::unsettled(&state.pool, &app.id)
        .await
        .map_err(db_internal)?;
    if unsettled > 0 {
        return Ok(Terminal::Unsettled(unsettled));
    }
    Ok(Terminal::Unresolved(
        "the exact pre-effect reset did not match the claim; no cleanup was attempted".into(),
    ))
}

/// Take the exact attempt for abort, clear both destination prefixes with
/// per-effect acknowledgements, and finish `aborted` only when every effect
/// was definitively acknowledged.
///
/// `begin_abort` refuses while *any* effect row is armed, including this
/// attempt's own: an empty list or a re-keyed token never stands in for a
/// lost acknowledgement. A clear whose own delete was not acknowledged leaves
/// that effect armed, so `finish_abort` cannot commit and the guarded delete
/// stays closed.
async fn settle_attempt(
    state: &AppState,
    app: &App,
    key: &str,
    generation: &str,
    claim_token: &str,
) -> Result<Terminal, ApiError> {
    let abort_token = crate::models::new_id();
    let outcome = crate::db::embargo::begin_abort(
        &state.pool,
        &app.id,
        generation,
        key,
        claim_token,
        &abort_token,
    )
    .await
    .map_err(db_internal)?;
    let abort_token = match outcome {
        crate::db::embargo::AbortOutcome::Aborting(row) => row.abort_token.unwrap_or(abort_token),
        crate::db::embargo::AbortOutcome::Unsettled(count) => {
            return Ok(Terminal::Unsettled(count));
        }
        crate::db::embargo::AbortOutcome::Missing => return Ok(Terminal::NotOwner),
        crate::db::embargo::AbortOutcome::Refused => return Ok(Terminal::NotOwner),
    };
    // The phase now owns the abort: no `arm_staging` can add another effect.

    if let Err(error) = clear_destination(state, app, generation, claim_token, &abort_token).await {
        tracing::warn!(
            error = %error,
            "transfer destination clear was not definitively acknowledged"
        );
        return Ok(Terminal::Unresolved(
            "the destination fleet/git clear was not definitively acknowledged".into(),
        ));
    }
    match crate::db::embargo::finish_abort(
        &state.pool,
        &app.id,
        generation,
        key,
        claim_token,
        &abort_token,
    )
    .await
    {
        Ok(true) => Ok(Terminal::Settled),
        Ok(false) => Ok(Terminal::Unresolved(
            "the destination still has an unsettled effect".into(),
        )),
        Err(error) => {
            tracing::warn!(error = %error, "transfer abort finish failed");
            Ok(Terminal::Unresolved(
                "the destination abort could not be closed".into(),
            ))
        }
    }
}

/// One install attempt. Every destination write happens here, after the
/// artifact has been fully spooled and verified.
#[allow(clippy::too_many_arguments)]
async fn install(
    state: &AppState,
    app: &App,
    source: &ArtifactSource,
    expected: &ExpectedTransfer,
    key: &str,
    spool_dir: &Path,
    generation: &str,
    claim_token: &str,
    launched: &mut bool,
) -> Result<Installed, Failure> {
    let verified = verify_transfer_artifact(source, expected).await?;
    validate_installable(state, &verified).await?;
    let (bucket, fleet_prefix) = split_fleet_bucket(&app.fleet_bucket)?;
    let dest_prefix = format!("{}/", fleet_prefix.trim_matches('/'));
    let dest_store = Store::new(
        state.config.s3_endpoint.clone(),
        bucket.to_string(),
        state.config.aws_region.clone(),
    );
    let dest_keys = Keys::runner(&state.config);

    // Plan every destination key before a single PUT: a key over S3's limit
    // must never leave a partially written destination.
    let plan = plan_objects(&verified, &dest_prefix)?;
    let expected_keys: BTreeSet<String> = plan.iter().map(|item| item.key.clone()).collect();
    if expected_keys.len() != plan.len() {
        return Err(Failure::Conflict {
            code: "transfer_manifest_invalid",
            message: "two artifact objects map to the same destination key".into(),
        });
    }

    // Spool and verify every object from the artifact store first. A spool
    // mismatch removes its file and aborts before any destination write.
    let mut spooled: Vec<Spooled> = Vec::with_capacity(plan.len());
    for (index, item) in plan.into_iter().enumerate() {
        let path = spool_dir.join(format!("{index}.object"));
        spool_verified_object(source, &item.entry, &path).await?;
        spooled.push(Spooled {
            entry: item.entry,
            key: item.key,
            path,
        });
    }
    let git_bundle = match &verified.git.entry {
        Some(entry) => {
            let path = spool_dir.join("project.bundle");
            spool_verified_object(source, entry, &path).await?;
            Some((entry.clone(), path))
        }
        None => None,
    };

    // Re-check every spool against the manifest immediately before install:
    // the digest proved what the store returned, this proves the local file
    // the PUT is about to read is still those exact bytes.
    for item in &spooled {
        recheck_spool(&item.entry, &item.path).await?;
    }

    // D1 is proven before any destination write: restore the exact exported
    // cell bytes into the operator's dedicated scratch store, run Cello's
    // export and PRAGMA integrity_check there, and only then install the
    // original verified bytes below. A materialized database without that
    // proof refuses; a declared-but-never-materialized one needs no scratch
    // store and is created empty at the destination.
    let _d1_proof = verify_d1_for_import(state, app, source, &verified, key).await?;

    // Objects: cells (including D1 cell bytes), R2 and both KV blob
    // namespaces. Each PUT is read back and checked for size, SHA-256 and the
    // exact preserved header set. The durable intent is armed immediately
    // before the one launch and cleared only by that call's successful reply;
    // an ambiguous reply leaves it armed and blocks every later reclaim,
    // abort and delete until a human inspects the destination.
    for item in &spooled {
        let headers = header_pairs(&item.entry);
        *launched = true;
        let intent = arm_effect(
            state,
            app,
            generation,
            claim_token,
            &format!("put:{}", item.key),
            crate::db::intent::Operation::Put,
        )
        .await?;
        storage::put_file(
            &dest_store,
            &dest_keys,
            &item.key,
            &item.path,
            item.entry.size,
            &headers,
        )
        .await?;
        clear_effect(state, &intent).await?;
        let expected = Fetched {
            size: item.entry.size,
            sha256: item.entry.sha256.clone(),
            headers,
        };
        storage::verify(&dest_store, &dest_keys, &item.key, &expected).await?;
    }

    // Prove the destination prefix holds exactly the installed set: no
    // concurrent writer slipped an object in, and every planned key landed.
    let listed = storage::list(&dest_store, &dest_keys, &dest_prefix).await?;
    let got: BTreeSet<String> = listed.into_iter().map(|object| object.key).collect();
    if got != expected_keys {
        let missing = expected_keys.difference(&got).count();
        let extra = got.difference(&expected_keys).count();
        return Err(Failure::Conflict {
            code: "transfer_install_incomplete",
            message: format!(
                "the destination fleet prefix does not hold exactly the artifact objects: {missing} missing, {extra} unexpected"
            ),
        });
    }
    // D1 bytes are ordinary cell objects, but the declared inventory is the
    // reason they are here: every declared cell with data must have landed
    // its owner and objects (a declared-but-absent database stays accepted).
    for view in &verified.d1 {
        if verified.cells.iter().all(|cell| cell.cell != view.cell) {
            continue;
        }
        let prefix = format!("{dest_prefix}cells/{}/", view.cell);
        if !got.iter().any(|key| key.starts_with(&prefix)) {
            return Err(Failure::Conflict {
                code: "transfer_d1_cell_missing",
                message: format!(
                    "declared D1 cell {} has source objects but none were installed",
                    view.cell
                ),
            });
        }
    }

    if let Some((entry, path)) = &git_bundle {
        recheck_spool(entry, path).await?;
        install_git(
            state,
            app,
            &verified.git,
            path,
            spool_dir,
            generation,
            claim_token,
            launched,
        )
        .await?;
    } else if verified.git.state != "empty" {
        return Err(Failure::Conflict {
            code: "transfer_git_mismatch",
            message: "the artifact declares an exported git history without a bundle".into(),
        });
    } else {
        // An empty artifact carries no history. The destination proved empty
        // above, so any local WAL mirror for this slug is an orphan from a
        // deleted or failed project; clear it instead of leaving git state the
        // source never had. The purge is one acknowledged effect.
        *launched = true;
        let intent = arm_effect(
            state,
            app,
            generation,
            claim_token,
            "git-empty-purge",
            crate::db::intent::Operation::Delete,
        )
        .await?;
        state
            .wal
            .purge(&app.slug)
            .await
            .map_err(|error| Failure::Internal(error.into()))?;
        clear_effect(state, &intent).await?;
    }

    let receipt = build_receipt(app, expected, &verified, key)?;
    Ok(Installed {
        receipt,
        project: verified.project,
    })
}

/// The installed objects and metadata, with the receipt not yet committed.
struct Installed {
    receipt: ImportReceipt,
    project: ProjectDoc,
}

/// Commit the receipt and metadata after the cancellable install has returned.
/// Nothing here runs under the deadline, so a completed receipt can never be
/// mistaken for a timed-out partial install.
async fn finish_import(
    state: &AppState,
    app: &App,
    key: &str,
    token: &str,
    installed: Installed,
) -> Result<ImportReceipt, Failure> {
    // The destination must still be held right before its metadata is
    // written; a concurrent activation is refused and the installed objects
    // are cleared by the caller.
    let state_name = db::get_project_state(&state.pool, &app.id)
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    if state_name != "held" {
        return Err(Failure::Conflict {
            code: "transfer_destination_not_held",
            message: format!("the destination project became {state_name:?} during the import"),
        });
    }
    complete(
        &state.pool,
        &app.id,
        key,
        token,
        &installed.project,
        &installed.receipt,
    )
    .await?;
    Ok(installed.receipt)
}

/// Stable, path-safe D1 scratch operation id from the destination project
/// and the import's operation key. The exporter's key is arbitrary bytes and
/// is never used as a path; the hash is domain-separated so two different
/// (project, key) pairs cannot collide by concatenation.
fn d1_operation_id(project_id: &str, operation_key: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"noite-transfer-d1\0");
    digest.update(project_id.as_bytes());
    digest.update(b"\0");
    digest.update(operation_key.as_bytes());
    let hex: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("d1-{}", &hex[..32])
}

/// The manifest's D1 declarations and the durable cell states that carry
/// them. A declaration absent from `cells` was never materialized at the
/// source (declared but empty), which is not missing bytes.
fn d1_inventory(verified: &VerifiedTransfer) -> Result<D1Inventory, Failure> {
    let declared: BTreeSet<&str> = verified.d1.iter().map(|view| view.cell.as_str()).collect();
    for cell in verified
        .cells
        .iter()
        .filter(|cell| cell.cell.starts_with("__D1Database:"))
    {
        if !declared.contains(cell.cell.as_str()) {
            return Err(Failure::Conflict {
                code: "transfer_d1_undeclared_cell",
                message: format!(
                    "durable D1 cell {} has no verified declaration; refusing to install D1 state \
                     the detached proof never covered (including a removed-binding export)",
                    cell.cell
                ),
            });
        }
    }
    Ok(D1Inventory {
        declarations: verified
            .d1
            .iter()
            .map(|view| DeclaredD1 {
                binding: view.binding.clone(),
                database: view.database.clone(),
                identity: view.identity.clone(),
                cell: view.cell.clone(),
            })
            .collect(),
        cells: verified
            .cells
            .iter()
            .filter(|cell| cell.cell.starts_with("__D1Database:"))
            .map(|cell| D1CellState {
                cell: cell.cell.clone(),
                epoch: cell.epoch,
            })
            .collect(),
    })
}

/// Whether any declared D1 database has a durable source cell. Only this
/// shape needs the detached restore/export; an empty declaration is created
/// at the destination without forcing scratch configuration.
fn d1_has_materialized(inventory: &D1Inventory) -> bool {
    inventory
        .declarations
        .iter()
        .any(|decl| inventory.cells.iter().any(|cell| cell.cell == decl.cell))
}

/// The verifier's read grant for the already-verified artifact. Only
/// cell/owner objects are passed: R2 and KV keys are tenant-controlled and
/// irrelevant to D1, and the verifier's key grammar must not narrow them.
fn d1_artifact_grant(source: &ArtifactSource, verified: &VerifiedTransfer) -> ArtifactGrant {
    ArtifactGrant {
        store: source.store.clone(),
        keys: source.keys.clone(),
        prefix: source.root.clone(),
        fleet_prefix: verified.manifest.source.fleet_prefix.clone(),
        objects: verified
            .manifest
            .objects
            .iter()
            .filter(|entry| matches!(entry.kind.as_str(), "owner" | "cell"))
            .map(|entry| VerifiedObject {
                kind: entry.kind.clone(),
                key: entry.key.clone(),
                size: entry.size,
                sha256: entry.sha256.clone(),
                headers: entry.headers.clone(),
            })
            .collect(),
    }
}

/// Whether the exact scratch operation still owns any durable obligation.
///
/// A crash can leave a scoped credential (live or revoking) or a cleanup lease
/// before `transfer_import.status` becomes `cleanup`, so a status check alone
/// would let an abort revoke bytes it does not own. The transient lease alone
/// is not proof either: the exact scope's scoped-credential rows and the exact
/// operation prefix are checked directly, and a database error fails closed.
async fn scratch_obligation_owned(
    state: &AppState,
    app_id: &str,
    key: &str,
) -> Result<bool, ApiError> {
    let operation_id = d1_operation_id(app_id, key);
    let scope = d1_scratch_scope(app_id, &operation_id);
    let lease: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM transfer_scratch_cleanup WHERE scope = ?")
            .bind(&scope)
            .fetch_optional(&state.pool)
            .await
            .map_err(db_internal)?;
    if lease.is_some() {
        return Ok(true);
    }
    let scoped: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM main.scoped_credential WHERE scope = ? LIMIT 1")
            .bind(&scope)
            .fetch_optional(&state.pool)
            .await
            .map_err(db_internal)?;
    if scoped.is_some() {
        return Ok(true);
    }
    if let Some(prefix) = d1_scratch_prefix(&state.config, &operation_id) {
        let rows = crate::db::scoped_credentials_for_prefix(&state.pool, &prefix)
            .await
            .map_err(db_internal)?;
        if !rows.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The stable DB scope for one operation's minted scratch key. It is a
/// runner-owned one-shot scope, not an app/environment tenant scope.
fn d1_scratch_scope(project_id: &str, operation_id: &str) -> String {
    format!("transfer:{project_id}:{operation_id}")
}

/// The exact prefix the child key may reach: the configured base plus the
/// verifier's derived operation directory. The trailing slash is required by
/// the provider's prefix policy.
fn d1_scratch_prefix(config: &Config, operation_id: &str) -> Option<String> {
    let scratch = config.transfer_scratch.as_ref()?;
    Some(format!(
        "{}/d1-verify/{operation_id}/",
        scratch.prefix.trim_end_matches('/')
    ))
}

fn d1_scratch_store(config: &Config) -> Option<Store> {
    config.transfer_scratch.as_ref().map(|scratch| {
        Store::new(
            scratch.endpoint.clone(),
            scratch.bucket.clone(),
            scratch.region.clone(),
        )
    })
}

fn d1_runtime(config: &Config) -> ScratchRuntime {
    ScratchRuntime::with_budget(
        config.cello_bin.clone(),
        exec::work_root(config),
        config.stop_budget_ms,
    )
}

/// Import-side D1 gate: materialized state must be verified in the scratch
/// store before the destination is touched; everything else is a no-op.
async fn verify_d1_for_import(
    state: &AppState,
    app: &App,
    source: &ArtifactSource,
    verified: &VerifiedTransfer,
    key: &str,
) -> Result<Option<D1VerificationSet>, Failure> {
    let inventory = d1_inventory(verified)?;
    if !d1_has_materialized(&inventory) {
        return Ok(None);
    }
    let Some(scratch_cfg) = state.config.transfer_scratch.as_ref() else {
        return Err(Failure::Conflict {
            code: "transfer_d1_scratch_not_configured",
            message: "the artifact has a materialized D1 database and needs a dedicated scratch \
                      store; set NOITE_TRANSFER_SCRATCH_ENDPOINT/_BUCKET/_PREFIX"
                .into(),
        });
    };
    if scratch_cfg.endpoint.trim_end_matches('/') != state.config.s3_endpoint.trim_end_matches('/')
    {
        return Err(Failure::Conflict {
            code: "transfer_d1_scratch_not_configured",
            message: "NOITE_TRANSFER_SCRATCH_ENDPOINT must be the configured scoped credential \
                      provider's endpoint (S3_ENDPOINT)"
                .into(),
        });
    }
    if scratch_cfg.bucket == state.config.s3_bucket {
        return Err(Failure::Conflict {
            code: "transfer_d1_scratch_not_configured",
            message: "NOITE_TRANSFER_SCRATCH_BUCKET must be a dedicated bucket, not the fleet \
                      bucket"
                .into(),
        });
    }
    let operation_id = d1_operation_id(&app.id, key);
    let scope = d1_scratch_scope(&app.id, &operation_id);
    let prefix = d1_scratch_prefix(&state.config, &operation_id).expect("scratch configured");
    let store = d1_scratch_store(&state.config).expect("scratch configured");
    let operator_keys = Keys::runner(&state.config);

    // Prove the bucket has no history with the runner's control credentials
    // before minting a child key for it. The verifier repeats this check with
    // the same keys immediately before the first scratch write.
    storage::require_unversioned(&store, &operator_keys)
        .await
        .map_err(Failure::Storage)?;

    let minted = crate::host::credentials::transfer_scratch_credentials(
        &state.pool,
        &state.config,
        &app.id,
        &scope,
        &scratch_cfg.bucket,
        &prefix,
    )
    .await
    .map_err(|error| {
        tracing::warn!(error = %format!("{error:#}"), operation_id, "D1 scratch key mint failed");
        Failure::Conflict {
            code: "transfer_d1_scratch_unavailable",
            message: "the runner could not mint a key for the D1 verification scratch store".into(),
        }
    })?;
    let scratch = ScratchGrant {
        store,
        keys: Keys {
            access_key_id: minted.access_key,
            secret_access_key: minted.secret_key,
            session_token: minted.session_token,
        },
        prefix: scratch_cfg.prefix.clone(),
    };
    let artifact = d1_artifact_grant(source, verified);
    let runtime = d1_runtime(&state.config);
    let result = verify_materialized_d1(
        operation_id,
        artifact,
        scratch,
        operator_keys,
        runtime,
        inventory,
    )
    .await;
    // Only release once cleanup is confirmed. A pending cleanup keeps the
    // minted key live so a retry or the sweep can own the scratch paths;
    // revoking the only cleanup grant would strand tenant D1 bytes.
    if !matches!(result, Err(D1VerifyError::CleanupPending(_))) {
        if let Err(error) =
            crate::host::credentials::release_transfer_scratch(&state.pool, &state.config, &scope)
                .await
        {
            tracing::warn!(
                error = %format!("{error:#}"),
                scope = %scope,
                "D1 scratch key release failed; the sweep retries"
            );
        }
    }
    result.map_err(d1_failure)
}

/// The production gate, independent of `AppState` so an integration test can
/// drive it against a real store and a pinned Cello binary. Proves the
/// scratch bucket has no version history, runs the detached restore/export/
/// replay, reaps on failure, and returns the per-declaration proof.
pub(crate) async fn verify_materialized_d1(
    operation_id: String,
    artifact: ArtifactGrant,
    scratch: ScratchGrant,
    operator_keys: Keys,
    runtime: ScratchRuntime,
    inventory: D1Inventory,
) -> Result<Option<D1VerificationSet>, D1VerifyError> {
    if !d1_has_materialized(&inventory) {
        return Ok(None);
    }
    // Version history is not reaped by deleting current keys, so prove the
    // bucket never enabled it before the first scratch write. The operator
    // control keys sign this check; the child grant covers only its prefix
    // and may not hold bucket-level permissions.
    storage::require_unversioned(&scratch.store, &operator_keys)
        .await
        .map_err(D1VerifyError::Transfer)?;
    match transfer_d1::verify_detached(transfer_d1::VerifyD1Request {
        operation_id: operation_id.clone(),
        artifact: artifact.clone(),
        scratch: scratch.clone(),
        runtime: runtime.clone(),
        inventory,
    })
    .await
    {
        Ok(set) => Ok(Some(set)),
        Err(error) => {
            // The verifier reaps its own path; this retry covers a failed or
            // partial cleanup and never settles the import.
            if let Err(child_reap) =
                transfer_d1::reap_obligation(&operation_id, &artifact, &scratch, &runtime.work_root)
                    .await
            {
                // The child grant may be unable to finish (store permission,
                // drain proof, a lost process). Retry the same persisted
                // obligation with runner-side control keys, constrained to
                // the exact derived scratch prefix and work dir. No root key
                // ever reaches the child.
                let operator_scratch = ScratchGrant {
                    store: scratch.store.clone(),
                    keys: operator_keys.clone(),
                    prefix: scratch.prefix.clone(),
                };
                if let Err(operator_reap) = transfer_d1::reap_persisted_obligation(
                    &operation_id,
                    &operator_scratch,
                    &runtime.work_root,
                )
                .await
                {
                    tracing::warn!(
                        error = %child_reap,
                        operator_error = %operator_reap,
                        operation_id,
                        "D1 verification cleanup still pending; keeping the one-operation key live"
                    );
                    return Err(D1VerifyError::CleanupPending(format!(
                        "scratch cleanup is not confirmed: {child_reap}; operator cleanup: {operator_reap}"
                    )));
                }
            }
            Err(error)
        }
    }
}

/// Map a typed D1 refusal. Data mismatches are 409s; store/subprocess/
/// cleanup failures are 500s. No message carries credentials or dump text.
fn d1_failure(error: D1VerifyError) -> Failure {
    use D1VerifyError as E;
    match error {
        E::Invalid(detail) => Failure::Conflict {
            code: "transfer_d1_verification_invalid",
            message: detail,
        },
        E::MissingOwner { cell } => Failure::Conflict {
            code: "transfer_d1_missing_owner",
            message: format!("D1 cell {cell} has no ownership record but the manifest records it as materialized"),
        },
        E::MissingExpectedState { cell, detail } => Failure::Conflict {
            code: "transfer_d1_missing_state",
            message: format!("D1 cell {cell} is missing expected state: {detail}"),
        },
        E::UnexpectedObject { key, cell } => Failure::Conflict {
            code: "transfer_d1_object_mismatch",
            message: format!("unexpected object {key} under D1 cell {cell}"),
        },
        E::ObjectMismatch { key, detail } => Failure::Conflict {
            code: "transfer_d1_object_mismatch",
            message: format!("artifact object {key} failed D1 verification: {detail}"),
        },
        E::Transfer(error) => Failure::Storage(error),
        E::CleanupPending(message) => Failure::CleanupPending {
            code: "transfer_d1_cleanup_pending",
            message,
        },
        other @ (E::DumpTooLarge { .. }
        | E::DumpUnsupported { .. }
        | E::DumpCorrupt { .. }
        | E::IntegrityFailed { .. }) => Failure::Conflict {
            code: "transfer_d1_verification_failed",
            message: other.to_string(),
        },
        E::Deploy(_) | E::Node(_) | E::DrainUnproven(_) | E::Cleanup(_) | E::Io(_) | E::Internal(_) => {
            Failure::Internal(anyhow::anyhow!("D1 verification failed: {error}"))
        }
    }
}

/// Best-effort reap after the import deadline cancelled `install` mid-flight.
/// A cancelled native child cannot run async cleanup, so the persisted
/// obligation is the only authority for what this operation wrote. The
/// one-operation key row is the proof an attempt minted anything at all; a
/// timeout before that point has nothing to reap.
async fn reap_cancelled_d1(
    state: &AppState,
    app_id: &str,
    key: &str,
    source: &ArtifactSource,
) -> bool {
    let Some(scratch_cfg) = state.config.transfer_scratch.as_ref() else {
        return false;
    };
    let operation_id = d1_operation_id(app_id, key);
    let scope = d1_scratch_scope(app_id, &operation_id);
    let Some(prefix) = d1_scratch_prefix(&state.config, &operation_id) else {
        // The stored operation can no longer be named; keep the claim in
        // cleanup rather than settling an obligation we cannot prove gone.
        return true;
    };
    match crate::db::scoped_credential(&state.pool, &scope).await {
        Ok(Some(row)) => {
            if let Err(error) =
                crate::host::credentials::transfer_scratch_identity(&state.config, &row)
            {
                // The row still names an old prefix/store; reaping today's
                // derivation would touch the wrong place and revoke the only
                // key for the old bytes.
                tracing::warn!(error = %error, operation_id, "cancelled D1 scratch identity changed; keeping the key");
                return true;
            }
        }
        Ok(None) => return false,
        Err(error) => {
            // A read error is not "no credential": keep the cleanup
            // obligation reachable and let the same-key retry settle it.
            tracing::warn!(error = %error, operation_id, "cancelled D1 credential read failed");
            return true;
        }
    }
    // Reuse the row this attempt recorded; never mint a second key just to
    // clean up. A mismatched row means cleanup cannot be confirmed.
    let Ok(minted) = crate::host::credentials::transfer_scratch_credentials(
        &state.pool,
        &state.config,
        app_id,
        &scope,
        &scratch_cfg.bucket,
        &prefix,
    )
    .await
    else {
        return true;
    };
    let Some(store) = d1_scratch_store(&state.config) else {
        return true;
    };
    let scratch = ScratchGrant {
        store,
        keys: Keys {
            access_key_id: minted.access_key,
            secret_access_key: minted.secret_key,
            session_token: minted.session_token,
        },
        prefix: scratch_cfg.prefix.clone(),
    };
    let artifact = ArtifactGrant {
        store: source.store.clone(),
        keys: source.keys.clone(),
        prefix: source.root.clone(),
        fleet_prefix: String::new(),
        objects: Vec::new(),
    };
    let runtime = d1_runtime(&state.config);
    let reaped = tokio::time::timeout(
        Duration::from_secs(60),
        transfer_d1::reap_obligation(&operation_id, &artifact, &scratch, &runtime.work_root),
    )
    .await;
    let mut pending = match reaped {
        Ok(Ok(())) => false,
        Ok(Err(error)) => {
            tracing::warn!(
                error = %error,
                operation_id,
                "cancelled D1 verification cleanup failed; trying operator cleanup"
            );
            true
        }
        Err(_) => {
            tracing::warn!(
                operation_id,
                "cancelled D1 verification cleanup timed out; trying operator cleanup"
            );
            true
        }
    };
    if pending {
        let operator_scratch = ScratchGrant {
            store: scratch.store.clone(),
            keys: Keys::runner(&state.config),
            prefix: scratch.prefix.clone(),
        };
        pending = transfer_d1::reap_persisted_obligation(
            &operation_id,
            &operator_scratch,
            &runtime.work_root,
        )
        .await
        .is_err();
    }
    if !pending {
        if let Err(error) =
            crate::host::credentials::release_transfer_scratch(&state.pool, &state.config, &scope)
                .await
        {
            tracing::warn!(
                error = %format!("{error:#}"),
                scope = %scope,
                "cancelled D1 scratch key release failed; the sweep retries"
            );
            pending = true;
        }
    }
    pending
}

struct Planned {
    entry: crate::service::transfer::ObjectEntry,
    key: String,
}

struct Spooled {
    entry: crate::service::transfer::ObjectEntry,
    key: String,
    path: PathBuf,
}

/// Map every artifact object to its destination key. Cell/owner, R2 and both
/// KV blob families are the verifier's classified view of the manifest; each
/// entry keeps its fleet-relative source key. The project document becomes
/// database rows and the git bundle goes through the WAL, so neither is an S3
/// install key.
fn plan_objects(verified: &VerifiedTransfer, dest_prefix: &str) -> Result<Vec<Planned>, Failure> {
    let fleet_prefix = &verified.manifest.source.fleet_prefix;
    let mut plan = Vec::new();
    for cell in &verified.cells {
        push_planned(&mut plan, &cell.owner, fleet_prefix, dest_prefix)?;
        for entry in &cell.data {
            push_planned(&mut plan, entry, fleet_prefix, dest_prefix)?;
        }
    }
    for entry in &verified.r2 {
        push_planned(&mut plan, entry, fleet_prefix, dest_prefix)?;
    }
    for entry in &verified.kv_blobs {
        push_planned(&mut plan, entry, fleet_prefix, dest_prefix)?;
    }
    for entry in &verified.kv_blobs_v2 {
        push_planned(&mut plan, entry, fleet_prefix, dest_prefix)?;
    }
    // The classified families partition every non-project/non-git object; a
    // count mismatch means the plan would silently drop or duplicate one.
    let expected = verified
        .manifest
        .objects
        .iter()
        .filter(|entry| entry.kind != "project" && entry.kind != "git")
        .count();
    if plan.len() != expected {
        return Err(Failure::Conflict {
            code: "transfer_manifest_invalid",
            message: "the artifact object families do not cover every installable object".into(),
        });
    }
    Ok(plan)
}

fn push_planned(
    plan: &mut Vec<Planned>,
    entry: &crate::service::transfer::ObjectEntry,
    fleet_prefix: &str,
    dest_prefix: &str,
) -> Result<(), Failure> {
    let source_key = entry
        .source_key
        .as_deref()
        .ok_or_else(|| Failure::Conflict {
            code: "transfer_manifest_invalid",
            message: format!("object {} has no source key", entry.key),
        })?;
    let tail = source_key
        .strip_prefix(fleet_prefix)
        .filter(|tail| !tail.is_empty())
        .ok_or_else(|| Failure::Conflict {
            code: "transfer_object_mismatch",
            message: format!("object {} is outside the artifact fleet prefix", entry.key),
        })?;
    let key = format!("{dest_prefix}{tail}");
    if key.len() > MAX_OBJECT_KEY_BYTES {
        return Err(Failure::Conflict {
            code: "transfer_key_too_long",
            message: format!(
                "an install key exceeds S3's {MAX_OBJECT_KEY_BYTES}-byte limit; nothing was written"
            ),
        });
    }
    plan.push(Planned {
        entry: entry.clone(),
        key,
    });
    Ok(())
}

fn header_pairs(entry: &crate::service::transfer::ObjectEntry) -> Vec<(String, String)> {
    entry
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

async fn recheck_spool(
    entry: &crate::service::transfer::ObjectEntry,
    path: &Path,
) -> Result<(), Failure> {
    let size = storage::file_size(path).await?;
    if size != entry.size {
        return Err(Failure::Conflict {
            code: "transfer_object_mismatch",
            message: format!("spooled object {} changed size before install", entry.key),
        });
    }
    let sha = storage::sha256_file(path).await?;
    if sha != entry.sha256 {
        return Err(Failure::Conflict {
            code: "transfer_object_mismatch",
            message: format!("spooled object {} changed digest before install", entry.key),
        });
    }
    Ok(())
}

/// Destination-specific checks the generic artifact verifier does not know:
/// env/secret names must be installable here, and the artifact's limits must
/// fit this installation's ceilings. A mismatch is a 409, never a clamp.
async fn validate_installable(
    state: &AppState,
    verified: &VerifiedTransfer,
) -> Result<(), Failure> {
    let doc = &verified.project;
    for record in &doc.env {
        if record.source.is_empty() && !name_valid(&record.name) {
            return Err(Failure::Conflict {
                code: "transfer_env_invalid",
                message: format!(
                    "env name {:?} is not a valid destination env name",
                    record.name
                ),
            });
        }
    }
    for name in &doc.secrets.names {
        if !name_valid(name) {
            return Err(Failure::Conflict {
                code: "transfer_secret_invalid",
                message: format!("secret name {name:?} is not a valid destination secret name"),
            });
        }
    }
    let limits = &doc.limits;
    // The installer writes limits on this instance's terms; the same bounds
    // the limits endpoint enforces apply, so an artifact cannot install a
    // policy the destination would refuse.
    limits::validate_set(
        state,
        limits.client_rpm,
        limits.app_rpm,
        limits.memory_mb,
        limits.cpu_max_percent,
        limits.pids_max,
        limits.sleep_after_s,
        limits.monthly_cap,
        Some(&limits.index_policy),
        limits.log_retention_days,
        limits.backups_keep,
    )
    .map_err(|error| Failure::Conflict {
        code: "transfer_limits_invalid",
        message: format!("{error}"),
    })?;
    Ok(())
}

fn build_receipt(
    app: &App,
    expected: &ExpectedTransfer,
    verified: &VerifiedTransfer,
    operation_key: &str,
) -> Result<ImportReceipt, Failure> {
    let secrets_required = verified.project.secrets.names.clone();
    let env: Vec<String> = verified
        .project
        .env
        .iter()
        .filter(|record| record.source.is_empty())
        .map(|record| record.name.clone())
        .collect();
    let mut warnings = vec![
        "the project stays held; activate it only after its secrets are re-set and it is deployed"
            .to_string(),
        "secret names are installed without values; a deploy refuses until each is re-set"
            .to_string(),
        "wake data is re-seeded from the installed cells; none was copied".to_string(),
    ];
    if verified.git.state == "empty" {
        warnings.push("the artifact carried no git history".to_string());
    }
    Ok(ImportReceipt {
        operation_key: operation_key.to_string(),
        project_id: app.id.clone(),
        source_project_id: expected.project_id.clone(),
        source_slug: app.slug.clone(),
        fence_id: expected.fence_id.clone(),
        manifest_sha256: expected.receipt.manifest_sha256.clone(),
        manifest_size: expected.receipt.manifest_size,
        project_sha256: verified.project_object.sha256.clone(),
        objects: verified
            .manifest
            .objects
            .iter()
            .filter(|entry| {
                matches!(
                    entry.kind.as_str(),
                    "cell" | "r2" | "kv-blob" | "kv-blob-v2" | "owner"
                )
            })
            .count() as u64,
        bytes: verified
            .manifest
            .objects
            .iter()
            .filter(|entry| {
                matches!(
                    entry.kind.as_str(),
                    "cell" | "r2" | "kv-blob" | "kv-blob-v2" | "owner"
                )
            })
            .map(|entry| entry.size)
            .sum(),
        cells: verified
            .cells
            .iter()
            .map(|cell| CellView {
                cell: cell.cell.clone(),
                node: cell.source_node.clone(),
                epoch: cell.epoch,
            })
            .collect(),
        d1: verified.manifest.d1.clone(),
        git: verified.manifest.git.clone(),
        secrets_required,
        env,
        state: "held".to_string(),
        warnings,
    })
}

/// Install the verified git bundle through the runner's WAL. The bundle is
/// already spooled and digest-checked; this proves its ref set and HEAD match
/// the manifest, imports it, then re-reads the mirror and compares again.
#[allow(clippy::too_many_arguments)]
async fn install_git(
    state: &AppState,
    app: &App,
    git: &VerifiedGit,
    bundle: &Path,
    spool_dir: &Path,
    generation: &str,
    claim_token: &str,
    launched: &mut bool,
) -> Result<(), Failure> {
    if git.state == "empty" {
        return Ok(());
    }
    let expected_refs = &git.refs;
    let bundle_heads = bundle_heads(bundle).await?;
    if &bundle_heads != expected_refs {
        return Err(Failure::Conflict {
            code: "transfer_git_mismatch",
            message: "the git bundle's refs differ from the manifest".into(),
        });
    }

    let scratch = spool_dir.join("git-bundle.git");
    if scratch.exists() {
        tokio::fs::remove_dir_all(&scratch)
            .await
            .map_err(|error| Failure::Internal(error.into()))?;
    }
    let scratch_arg = format!("--git-dir={}", scratch.display());
    let bundle_arg = bundle.to_string_lossy().into_owned();
    exec::run_cmd(
        "git",
        &["init", "--bare", "-q", scratch.to_str().unwrap_or_default()],
        None,
        &[],
        Duration::from_secs(60),
    )
    .await
    .map_err(git_internal)?;
    // `verify` refuses a bundle whose prerequisites are missing and a bundle
    // with a bad header; it is the first check a reader of a foreign bundle
    // should make.
    exec::run_cmd(
        "git",
        &[&scratch_arg, "bundle", "verify", &bundle_arg],
        None,
        &[],
        Duration::from_secs(120),
    )
    .await
    .map_err(|error| Failure::Conflict {
        code: "transfer_git_mismatch",
        message: format!("the artifact git bundle is not verifiable: {error}"),
    })?;
    exec::run_cmd(
        "git",
        &[
            &scratch_arg,
            "fetch",
            "--force",
            "--no-tags",
            "--quiet",
            &bundle_arg,
            "+refs/*:refs/*",
        ],
        None,
        &[],
        Duration::from_secs(300),
    )
    .await
    .map_err(git_internal)?;
    let fetched = git_refs(&scratch).await?;
    if &fetched != expected_refs {
        return Err(Failure::Conflict {
            code: "transfer_git_mismatch",
            message: "the git bundle does not carry exactly the manifest refs".into(),
        });
    }
    if let Some(head) = &git.head {
        let Some(refname) = head_ref(expected_refs, head) else {
            return Err(Failure::Conflict {
                code: "transfer_git_head_unresolved",
                message: "the manifest's git HEAD is not the tip of any ref in the bundle".into(),
            });
        };
        tokio::fs::write(scratch.join("HEAD"), format!("ref: {refname}\n"))
            .await
            .map_err(|error| Failure::Internal(error.into()))?;
    }

    let options = ryuz_git::import::ImportOptions {
        verify: true,
        message: Some("transfer import".into()),
        ..ryuz_git::import::ImportOptions::default()
    };
    *launched = true;
    let intent = arm_effect(
        state,
        app,
        generation,
        claim_token,
        "git-import",
        crate::db::intent::Operation::Put,
    )
    .await?;
    ryuz_git::import::import_repo(&state.wal, &app.slug, &scratch, &options)
        .await
        .map_err(git_import_failure)?;
    clear_effect(state, &intent).await?;

    let mirror = state
        .wal
        .ensure_synced(&app.slug)
        .await
        .map_err(|error| git_internal(error.into()))?;
    let installed = git_refs(&mirror).await?;
    if &installed != expected_refs {
        return Err(Failure::Conflict {
            code: "transfer_git_mismatch",
            message: "the installed mirror refs differ from the manifest".into(),
        });
    }
    // A refs-only export declares no HEAD (`git bundle create --all` carries
    // refs, not a detached head). Compare the installed HEAD only when the
    // manifest declared one; an empty `head` must not reject a valid export.
    if let Some(head) = &git.head {
        let installed_head = head_sha(&mirror).await?;
        if installed_head.as_deref() != Some(head.as_str()) {
            return Err(Failure::Conflict {
                code: "transfer_git_mismatch",
                message: "the installed mirror HEAD differs from the manifest".into(),
            });
        }
    }
    Ok(())
}

fn git_internal(error: anyhow::Error) -> Failure {
    Failure::Internal(error)
}

fn git_import_failure(error: ryuz_git::import::ImportError) -> Failure {
    use ryuz_git::import::ImportError as E;
    match &error {
        E::Store(_) | E::Io(_) | E::Wal(_) | E::Git(_) | E::Json(_) => {
            Failure::Internal(anyhow::anyhow!("git import failed: {error}"))
        }
        _ => Failure::Conflict {
            code: "transfer_git_install_failed",
            message: format!("the artifact git bundle could not be installed: {error}"),
        },
    }
}

/// The ref a manifest HEAD sha lives at; branches win over tags/other refs.
fn head_ref<'a>(refs: &'a BTreeMap<String, String>, head: &str) -> Option<&'a str> {
    let mut candidates: Vec<(&String, &String)> = refs
        .iter()
        .filter(|(_, sha)| sha.as_str() == head)
        .collect();
    candidates.sort_by_key(|(name, _)| {
        if name.as_str() == "refs/heads/main" {
            0
        } else if name.starts_with("refs/heads/") {
            1
        } else {
            2
        }
    });
    candidates.first().map(|(name, _)| name.as_str())
}

async fn bundle_heads(bundle: &Path) -> Result<BTreeMap<String, String>, Failure> {
    let output = exec::run_cmd(
        "git",
        &["bundle", "list-heads", bundle.to_str().unwrap_or_default()],
        None,
        &[],
        Duration::from_secs(60),
    )
    .await
    .map_err(|error| Failure::Conflict {
        code: "transfer_git_mismatch",
        message: format!("the artifact git bundle cannot be listed: {error}"),
    })?;
    let mut refs = BTreeMap::new();
    for line in output.lines() {
        let Some((sha, name)) = line.split_once(' ') else {
            continue;
        };
        if !name.starts_with("refs/") {
            // `HEAD` is recorded by `bundle create ... HEAD`; the manifest's
            // refs list never contains it, and its sha is checked separately.
            continue;
        }
        refs.insert(name.trim().to_string(), sha.trim().to_string());
    }
    Ok(refs)
}

async fn git_refs(bare: &Path) -> Result<BTreeMap<String, String>, Failure> {
    let output = exec::run_cmd_output(
        "git",
        &[
            "for-each-ref",
            "--format=%(refname)%1f%(objectname)",
            "refs/",
        ],
        Some(bare),
        &[],
        Duration::from_secs(60),
    )
    .await
    .map_err(git_internal)?;
    if !output.status.success() {
        return Err(Failure::Conflict {
            code: "transfer_git_mismatch",
            message: format!(
                "git for-each-ref failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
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

async fn head_sha(bare: &Path) -> Result<Option<String>, Failure> {
    let output = exec::run_cmd_output(
        "git",
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        Some(bare),
        &[],
        Duration::from_secs(30),
    )
    .await
    .map_err(git_internal)?;
    if !output.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok((!sha.is_empty()).then_some(sha))
}

/// Abandon one stuck import claim (`POST …/transfer/import/abandon`). An
/// operator uses this when the import process is known to be dead and the
/// one-hour stale lease is too long to wait: the destination is moved
/// `staging -> aborting` under the exact operation/generation/claim token (or
/// an existing `aborting` abort is resumed for that same identity), each
/// fleet/git deletion is armed and acknowledged per effect, and only then does
/// the embargo become `aborted`. Guarded delete is the exit.
///
/// This route never owns a detached D1 scratch obligation. A `cleanup` claim,
/// its exact durable cleanup lease, or a scoped credential for the exact
/// scratch operation refuses the abort before any phase move; only the
/// same-key import cleanup retries and closes it. Any armed
/// `project_data_intent` also refuses before any clear. A clear whose own
/// delete is not acknowledged leaves that effect armed and the destination
/// unresolved; there is no re-key, adoption or public resolution route. A live
/// import must not be abandoned: it will keep writing until its next claim
/// check, so only use this for a process that is gone.
pub async fn abandon(
    state: &AppState,
    access: &Access,
    project: &str,
    body: AbandonBody,
) -> Result<AbandonReceipt, ApiError> {
    let resolved = {
        let trimmed = project.trim();
        match crate::api::farol_projects::resolve_project(&state.pool, trimmed).await {
            Ok(app) => Some(app),
            Err(ApiError::NotFound(_)) => None,
            Err(error) => return Err(error),
        }
    };
    let canonical = resolved
        .as_ref()
        .map(|app| app.id.as_str())
        .unwrap_or_else(|| project.trim());
    if !access.allows(Scope::ProjectDeploy, Some(canonical), None) {
        if auditable_own_project(access, canonical) {
            audit(state, access, canonical, "denied").await;
        }
        return Err(ApiError::forbidden(
            "grant does not allow deploying to this project",
        ));
    }
    let app = resolved.ok_or_else(|| ApiError::not_found("project not found"))?;
    let key = idem_key(&body.operation_key)?;
    // Serialize with a live in-process import: abandoning must never race
    // one. If this process's import is alive the lock waits for it, and the
    // claim then answers `not running`/`missing` instead of being closed.
    let _lifecycle = project_lock::acquire(&app.id).await;

    // One operation may be retried here after a suspended cleanup: the
    // `aborting` phase is the durable authorization, so the claim row's
    // current status never gates this path. A missing row is equally
    // recoverable when the embargo still stores the exact claim token.
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT status, started_at FROM transfer_import \
         WHERE project_id = ? AND operation_key = ?",
    )
    .bind(&app.id)
    .bind(&key)
    .fetch_optional(&state.pool)
    .await
    .map_err(db_internal)?;
    let embargo = crate::db::embargo::get(&state.pool, &app.id)
        .await
        .map_err(db_internal)?
        .ok_or_else(|| {
            ApiError::conflict_code(
                "transfer_destination_embargo_missing",
                "the destination has no transfer write embargo",
            )
        })?;
    if embargo.operation_key != key {
        audit(state, access, &app.id, "denied").await;
        return Err(ApiError::conflict_code(
            "transfer_destination_embargoed",
            "the write embargo belongs to another operationKey",
        ));
    }
    // A detached D1 scratch obligation is not staged cleanup. Its `cleanup`
    // claim, its exact durable cleanup lease, or a scoped credential for the
    // exact scratch operation may survive a crash before status=cleanup; none
    // may be revoked by an abort. Only the same-key import cleanup owns them.
    let status = row.as_ref().map(|(status, _)| status.as_str());
    if status == Some("cleanup") || scratch_obligation_owned(state, &app.id, &key).await? {
        audit(state, access, &app.id, "denied").await;
        return Err(ApiError::conflict_code(
            "transfer_d1_cleanup_pending",
            "the detached D1 scratch obligation is still owned; retry the same operationKey's /transfer/import cleanup instead of abandoning or deleting it",
        ));
    }
    if embargo.phase == "aborted" {
        // The cleanup already committed: a lost response must not turn into
        // "unknown". The phase is the proof; the key is closed.
        audit(state, access, &app.id, "abandoned").await;
        return Ok(AbandonReceipt {
            operation_key: key,
            project_id: app.id,
            status: "failed".to_string(),
        });
    }
    if !matches!(embargo.phase.as_str(), "staging" | "aborting") {
        audit(state, access, &app.id, "denied").await;
        return Err(ApiError::conflict_code(
            "transfer_claim_not_running",
            format!(
                "the destination embargo is {:?}; a completed staged copy needs the release path, not abandon",
                embargo.phase
            ),
        ));
    }
    // A retry in `aborting` uses the token the abort already owns; a first
    // abandon uses the running claim's token (or the token still stored on
    // the row after a crash between closing the claim and moving the phase).
    let claim_token = if embargo.phase == "aborting" {
        embargo.claim_token.clone()
    } else if let Some((_, token)) = &row {
        Some(token.clone())
    } else {
        embargo.claim_token.clone()
    };
    let Some(claim_token) = claim_token else {
        audit(state, access, &app.id, "denied").await;
        return Err(ApiError::conflict_code(
            "transfer_claim_missing",
            "the staging claim token is gone; no abort can be attributed",
        ));
    };
    let terminal = settle_attempt(state, &app, &key, &embargo.generation, &claim_token).await?;
    match terminal {
        Terminal::Settled => {
            audit(state, access, &app.id, "abandoned").await;
            Ok(AbandonReceipt {
                operation_key: key,
                project_id: app.id,
                status: "failed".to_string(),
            })
        }
        Terminal::Unresolved(reason) => {
            audit(state, access, &app.id, "failed").await;
            Err(unresolved_error(&reason))
        }
        Terminal::Unsettled(count) => {
            audit(state, access, &app.id, "denied").await;
            Err(unsettled_error(count))
        }
        Terminal::ScratchOwned => {
            audit(state, access, &app.id, "denied").await;
            Err(scratch_pending_error())
        }
        Terminal::NotOwner => {
            audit(state, access, &app.id, "denied").await;
            Err(ApiError::conflict_code(
                "transfer_claim_lost",
                "the staging claim no longer owns the write embargo; nothing was abandoned",
            ))
        }
    }
}

/// The stale-resume proof. It runs inside the claim's `BEGIN IMMEDIATE`
/// transaction, so a concurrent activation, fence or newer claim is seen
/// atomically with the token reset. Refusal keeps the destination bytes.
async fn prove_resumable(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    project_id: &str,
    key: &str,
) -> Result<(), ClaimError> {
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM project_state WHERE app_id = ?")
            .bind(project_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(ClaimError::Sql)?;
    if state.as_deref() != Some("held") {
        return Err(ClaimError::ResumeUnproven(format!(
            "the destination is {}; a stale running claim cannot resume onto a non-held project",
            state.unwrap_or_else(|| "active".into())
        )));
    }
    let fenced: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM project_fence WHERE app_id = ? AND state <> 'resumed' LIMIT 1",
    )
    .bind(project_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(ClaimError::Sql)?;
    if fenced.is_some() {
        return Err(ClaimError::ResumeUnproven(
            "the destination has a live migration fence; a stale running claim cannot resume through it"
                .into(),
        ));
    }
    let other: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM transfer_import WHERE project_id = ? AND operation_key <> ? LIMIT 1",
    )
    .bind(project_id)
    .bind(key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(ClaimError::Sql)?;
    if other.is_some() {
        return Err(ClaimError::ResumeUnproven(
            "another import claim exists for this destination; a stale running claim cannot prove it owns the prefix"
                .into(),
        ));
    }
    for (reason, sql) in EMPTY_SQL {
        // Any armed effect, including this attempt's own, is an unknown
        // remote outcome. A stale token or a re-keyed row is never proof that
        // it is safe to reclaim over it; keep every byte.
        let found: Option<i64> = sqlx::query_scalar(*sql)
            .bind(project_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(ClaimError::Sql)?;
        if found.is_some() {
            return Err(ClaimError::ResumeUnproven(format!(
                "the destination has {reason}; a stale running claim cannot resume over them"
            )));
        }
    }
    Ok(())
}

/// Claim `(destination, operationKey)` and prove the destination is held and
/// empty in the same `BEGIN IMMEDIATE` transaction as the insert. A first
/// request sees a dirty destination and inserts nothing; a replay of a
/// completed key returns its receipt; a stale running key is reclaimed only
/// through [`prove_resumable`].
async fn claim(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    key: &str,
    principal_id: &str,
    hash: &str,
) -> Result<Claim, ClaimError> {
    let mut tx = authority::begin_immediate(pool)
        .await
        .map_err(ClaimError::Sql)?;
    // The destination's positive proof is its embargo row, read in this same
    // write transaction. A held app with no row is not evidence; a row owned
    // by another operation or a later phase cannot be imported into.
    let embargo: Option<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT phase, operation_key, claim_token, generation \
         FROM project_write_embargo WHERE app_id = ?",
    )
    .bind(project_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ClaimError::Sql)?;
    let Some((embargo_phase, embargo_key, embargo_claim, embargo_generation)) = embargo else {
        return Err(ClaimError::EmbargoMissing);
    };
    if !matches!(
        embargo_phase.as_str(),
        "quarantine" | "staging" | "staged" | "aborted" | "aborting"
    ) {
        return Err(ClaimError::EmbargoRefused(format!(
            "the embargo is in phase {embargo_phase:?}"
        )));
    }
    let row: Option<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT body_hash, status, receipt, started_at FROM transfer_import \
         WHERE project_id = ? AND operation_key = ?",
    )
    .bind(project_id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ClaimError::Sql)?;

    if let Some((stored_hash, status, receipt, started_at)) = row {
        if stored_hash != hash {
            if embargo_key != key {
                return Err(ClaimError::EmbargoRefused(format!(
                    "the embargo belongs to operation {embargo_key:?}"
                )));
            }
            return Ok(Claim::Mismatch);
        }
        return match status.as_str() {
            "completed" => {
                if embargo_key != key {
                    return Err(ClaimError::EmbargoRefused(format!(
                        "the embargo belongs to operation {embargo_key:?}"
                    )));
                }
                if embargo_phase != "staged" {
                    return Err(ClaimError::EmbargoRefused(format!(
                        "a completed import requires a staged embargo, found {embargo_phase:?}"
                    )));
                }
                match receipt {
                    Some(json) => match serde_json::from_str::<ImportReceipt>(&json) {
                        Ok(receipt) => Ok(Claim::Replay(Box::new(receipt))),
                        Err(error) => {
                            tracing::warn!(error = %error, "stored import receipt is unreadable");
                            Err(ClaimError::Corrupt(
                                "stored import receipt is unreadable".into(),
                            ))
                        }
                    },
                    None => Err(ClaimError::Corrupt("stored import receipt is empty".into())),
                }
            }
            "cleanup" => {
                // A cleanup claim only settles old scratch; it never writes
                // the destination by itself. It stays reachable when the
                // destination attempt already moved through abort/reset.
                if !matches!(
                    embargo_phase.as_str(),
                    "quarantine" | "staging" | "staged" | "aborting" | "aborted"
                ) {
                    return Err(ClaimError::EmbargoRefused(format!(
                        "a cleanup claim requires a scratch-phase embargo, found {embargo_phase:?}"
                    )));
                }
                Ok(Claim::Cleanup)
            }
            "running" => {
                if embargo_key != key {
                    return Err(ClaimError::EmbargoRefused(format!(
                        "the embargo belongs to operation {embargo_key:?}"
                    )));
                }
                if embargo_phase != "staging" {
                    return Err(ClaimError::EmbargoRefused(format!(
                        "a running import requires a staging embargo, found {embargo_phase:?}"
                    )));
                }
                let stale = crate::models::parse_time(&started_at)
                    .map(|started| {
                        chrono::Utc::now()
                            .signed_duration_since(started)
                            .num_seconds()
                            > STALE_RUNNING_SECS
                    })
                    .unwrap_or(false);
                if !stale {
                    return Ok(Claim::InProgress);
                }
                // The stale reclaim is authorized by the exact claim token
                // still stored on the embargo, not by age alone.
                if embargo_claim.as_deref() != Some(started_at.as_str()) {
                    return Err(ClaimError::ClaimLost);
                }
                // A stale row proves only that its writer stopped. Reclaim
                // it only while the destination is still held, empty,
                // unfenced and has no newer claim; otherwise keep every byte
                // and let the operator decide.
                prove_resumable(&mut tx, project_id, key).await?;
                let token = crate::models::now_iso();
                let bound = sqlx::query(
                    "UPDATE project_write_embargo SET claim_token = ?, updated_at = ? \
                     WHERE app_id = ? AND generation = ? AND operation_key = ? \
                     AND phase = 'staging' AND claim_token = ?",
                )
                .bind(&token)
                .bind(&token)
                .bind(project_id)
                .bind(&embargo_generation)
                .bind(key)
                .bind(&started_at)
                .execute(&mut *tx)
                .await
                .map_err(ClaimError::Sql)?;
                if bound.rows_affected() != 1 {
                    return Err(ClaimError::ClaimLost);
                }
                let reset = sqlx::query(
                    "UPDATE transfer_import SET status = 'running', started_at = ?, \
                     finished_at = NULL, receipt = NULL \
                     WHERE project_id = ? AND operation_key = ? AND status = 'running' \
                     AND started_at = ?",
                )
                .bind(&token)
                .bind(project_id)
                .bind(key)
                .bind(&started_at)
                .execute(&mut *tx)
                .await
                .map_err(ClaimError::Sql)?;
                if reset.rows_affected() == 1 {
                    tx.commit().await.map_err(ClaimError::Sql)?;
                    Ok(Claim::Resume(token))
                } else {
                    Ok(Claim::InProgress)
                }
            }
            "failed" => {
                if embargo_key != key {
                    return Err(ClaimError::EmbargoRefused(format!(
                        "the embargo belongs to operation {embargo_key:?}"
                    )));
                }
                if !matches!(embargo_phase.as_str(), "staging" | "staged" | "aborted") {
                    return Err(ClaimError::EmbargoRefused(format!(
                        "a failed import requires a staging, staged or aborted embargo, found {embargo_phase:?}"
                    )));
                }
                Ok(Claim::Failed)
            }
            _ => Ok(Claim::Failed),
        };
    }

    // Fresh claim: a pending cleanup owns this destination's scratch
    // ownership; no new key may bypass it.
    let cleanup: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM transfer_import WHERE project_id = ? AND status = 'cleanup' LIMIT 1",
    )
    .bind(project_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ClaimError::Sql)?;
    let cutoff = format!("-{} seconds", crate::db::TRANSFER_CLEANUP_LEASE_SECS);
    let cleanup_owner: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM transfer_scratch_cleanup \
         WHERE scope LIKE 'transfer:' || ? || ':%' \
         AND claimed_at >= datetime('now', ?) LIMIT 1",
    )
    .bind(project_id)
    .bind(&cutoff)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ClaimError::Sql)?;
    if cleanup.is_some() || cleanup_owner.is_some() {
        return Ok(Claim::CleanupPending);
    }
    // The destination must be held and empty, checked inside the same write
    // transaction that inserts the claim.
    let state_row: Option<(String,)> =
        sqlx::query_as("SELECT state FROM project_state WHERE app_id = ?")
            .bind(project_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(ClaimError::Sql)?;
    let state_name = state_row
        .map(|(state,)| state)
        .unwrap_or_else(|| "active".to_string());
    if state_name != "held" {
        return Err(ClaimError::NotHeld(state_name));
    }
    let fenced: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM project_fence WHERE app_id = ? AND state <> 'resumed' LIMIT 1",
    )
    .bind(project_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ClaimError::Sql)?;
    if fenced.is_some() {
        return Err(ClaimError::Fenced);
    }
    for (reason, sql) in EMPTY_SQL {
        let found: Option<i64> = sqlx::query_scalar(*sql)
            .bind(project_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(ClaimError::Sql)?;
        if found.is_some() {
            return Err(ClaimError::Dirty(reason));
        }
    }
    if cleanup.is_some() || cleanup_owner.is_some() {
        return Ok(Claim::CleanupPending);
    }
    if embargo_key != key {
        return Err(ClaimError::EmbargoRefused(format!(
            "the embargo belongs to operation {embargo_key:?}"
        )));
    }
    if embargo_phase != "quarantine" {
        return Err(ClaimError::EmbargoRefused(format!(
            "a fresh import requires a quarantine embargo, found {embargo_phase:?}"
        )));
    }
    let token = crate::models::now_iso();
    let bound = sqlx::query(
        "UPDATE project_write_embargo SET phase = 'staging', claim_token = ?, updated_at = ? \
         WHERE app_id = ? AND generation = ? AND operation_key = ? AND phase = 'quarantine'",
    )
    .bind(&token)
    .bind(&token)
    .bind(project_id)
    .bind(&embargo_generation)
    .bind(key)
    .execute(&mut *tx)
    .await
    .map_err(ClaimError::Sql)?;
    if bound.rows_affected() != 1 {
        return Err(ClaimError::EmbargoRefused(
            "the quarantine row changed before staging could begin".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO transfer_import \
         (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
         VALUES (?, ?, ?, ?, 'running', NULL, ?, NULL)",
    )
    .bind(project_id)
    .bind(key)
    .bind(principal_id)
    .bind(hash)
    .bind(&token)
    .execute(&mut *tx)
    .await
    .map_err(ClaimError::Sql)?;
    tx.commit().await.map_err(ClaimError::Sql)?;
    Ok(Claim::Run(token))
}

/// Settle a `cleanup` claim without installing anything.
///
/// The dedicated scratch obligation keeps its own durable lease and credential
/// accounting: it is settled only after the reap reports success *and* the
/// exact operation prefix has no credential row, with a database error never
/// read as "empty". Once scratch is settled, only the exact cleanup claim is
/// closed; the destination phase is never moved here. An `aborting`
/// destination continues under its own exact abort authority; every other
/// phase is left for the explicit abandon/release path, and nothing here
/// revisits a `staged` copy or clears destination state by itself.
async fn settle_cleanup_claim(
    state: &AppState,
    access: &Access,
    app: &App,
    key: &str,
) -> Result<ImportReceipt, ApiError> {
    let operation_id = d1_operation_id(&app.id, key);
    let scope = d1_scratch_scope(&app.id, &operation_id);
    let Some(scratch_cfg) = state.config.transfer_scratch.as_ref() else {
        return Err(ApiError::conflict_code(
            "transfer_d1_cleanup_pending",
            "detached D1 scratch cleanup is pending but the scratch store is unconfigured; it stays owned",
        ));
    };
    let Some(prefix) = d1_scratch_prefix(&state.config, &operation_id) else {
        return Err(ApiError::conflict_code(
            "transfer_d1_cleanup_pending",
            "detached D1 scratch cleanup is pending but its prefix is unavailable",
        ));
    };
    // The persisted row must name today's exact scope-derived prefix and
    // store before any lease, reap, mark or revoke. A changed scratch prefix
    // or endpoint is drift, not an empty prefix: keep the row and its bytes.
    let existing = crate::db::scoped_credential(&state.pool, &scope)
        .await
        .map_err(db_internal)?;
    if let Some(row) = &existing {
        if let Err(error) = crate::host::credentials::transfer_scratch_identity(&state.config, row)
        {
            audit(state, access, &app.id, "failed").await;
            return Err(ApiError::conflict_code(
                "transfer_d1_cleanup_pending",
                format!(
                    "detached D1 scratch identity does not match today's configuration: {error}; restore the prior NOITE_TRANSFER_SCRATCH_* values and retry this operationKey"
                ),
            ));
        }
    }
    for row in crate::db::scoped_credentials_for_prefix(&state.pool, &prefix)
        .await
        .map_err(db_internal)?
    {
        if row.scope != scope {
            audit(state, access, &app.id, "failed").await;
            return Err(ApiError::conflict_code(
                "transfer_d1_cleanup_pending",
                "another transfer scratch scope reaches this operation prefix; keeping both; restore the prior NOITE_TRANSFER_SCRATCH_* values before retrying",
            ));
        }
        if let Err(error) = crate::host::credentials::transfer_scratch_identity(&state.config, &row)
        {
            audit(state, access, &app.id, "failed").await;
            return Err(ApiError::conflict_code(
                "transfer_d1_cleanup_pending",
                format!("detached D1 scratch identity does not match today's configuration: {error}; restore the prior NOITE_TRANSFER_SCRATCH_* values and retry this operationKey"),
            ));
        }
    }
    // One serialized owner for the bounded network reap. A database failure
    // is not contention: it must never be mistaken for an owned lease or for
    // a settled obligation.
    let owned = crate::db::claim_transfer_cleanup(&state.pool, &scope)
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "detached D1 cleanup lease failed");
            ApiError::internal("detached D1 cleanup state is unavailable")
        })?;
    if !owned {
        return Err(ApiError::conflict_code(
            "transfer_d1_cleanup_pending",
            "another cleanup owns this detached D1 scratch operation",
        ));
    }
    let scratch = ScratchGrant {
        store: Store::new(
            scratch_cfg.endpoint.clone(),
            scratch_cfg.bucket.clone(),
            scratch_cfg.region.clone(),
        ),
        keys: Keys::runner(&state.config),
        prefix: scratch_cfg.prefix.clone(),
    };
    let cleaned = tokio::time::timeout(
        Duration::from_secs(120),
        transfer_d1::reap_persisted_obligation(
            &operation_id,
            &scratch,
            &exec::work_root(&state.config),
        ),
    )
    .await
    .map(|result| result.is_ok())
    .unwrap_or(false);
    let mut scratch_settled = cleaned;
    if cleaned {
        // The exact scope release is the first definitive acknowledgement.
        if let Err(error) =
            crate::host::credentials::release_transfer_scratch(&state.pool, &state.config, &scope)
                .await
        {
            tracing::warn!(error = %format!("{error:#}"), "transfer scratch key release failed");
            scratch_settled = false;
        }
        if scratch_settled {
            // A row already marked revoking needs the normal sweep; run it
            // and then prove the exact operation prefix has no row at all.
            // `sweep` reports 0 on its own list failure, so its count is not
            // evidence; the scoped read is.
            // Both the exact scope and the exact prefix must be row-free.
            // A read error is never "empty".
            match crate::db::scoped_credentials_for_prefix(&state.pool, &prefix).await {
                Ok(rows) if rows.is_empty() => {
                    scratch_settled = match crate::db::scoped_credential(&state.pool, &scope).await
                    {
                        Ok(None) => true,
                        Ok(Some(_)) => false,
                        Err(error) => {
                            tracing::warn!(error = %error, "transfer scratch credential read failed");
                            false
                        }
                    };
                }
                Ok(_) => {
                    let _ = crate::host::credentials::sweep(&state.pool, &state.config).await;
                    scratch_settled = match (
                        crate::db::scoped_credentials_for_prefix(&state.pool, &prefix).await,
                        crate::db::scoped_credential(&state.pool, &scope).await,
                    ) {
                        (Ok(rows), Ok(None)) => rows.is_empty(),
                        (Ok(_), Ok(Some(_))) => false,
                        (Err(error), _) | (_, Err(error)) => {
                            tracing::warn!(error = %error, "transfer scratch credential read failed");
                            false
                        }
                    };
                }
                Err(error) => {
                    tracing::warn!(error = %error, "transfer scratch credential read failed");
                    scratch_settled = false;
                }
            }
        }
    }
    if let Err(error) = crate::db::release_transfer_cleanup(&state.pool, &scope).await {
        // The lease expires on its own; settlement is unaffected.
        tracing::warn!(error = %error, "detached D1 cleanup lease release failed");
    }
    if !scratch_settled {
        audit(state, access, &app.id, "failed").await;
        return Err(ApiError::conflict_code(
            "transfer_d1_cleanup_pending",
            "detached D1 scratch cleanup is still pending; retry this operationKey after it settles",
        ));
    }

    // Scratch is settled. Read the destination's exact attempt before
    // touching the cleanup row: an `aborting` phase is authorized only by
    // its stored claim token, and closing a row that token does not name
    // would leave the abort with no reachable authority.
    let embargo = crate::db::embargo::get(&state.pool, &app.id)
        .await
        .map_err(db_internal)?
        .ok_or_else(|| {
            ApiError::conflict_code(
                "transfer_destination_embargo_missing",
                "the destination's write embargo disappeared; no cleanup is authorized",
            )
        })?;
    let cleanup_token: Option<String> = sqlx::query_scalar(
        "SELECT started_at FROM transfer_import \
         WHERE project_id = ? AND operation_key = ? AND status = 'cleanup'",
    )
    .bind(&app.id)
    .bind(key)
    .fetch_optional(&state.pool)
    .await
    .map_err(db_internal)?;
    let Some(cleanup_token) = cleanup_token else {
        audit(state, access, &app.id, "failed").await;
        return Err(ApiError::conflict_code(
            "transfer_d1_cleanup_pending",
            "the cleanup claim disappeared before it could be closed; the destination phase is unchanged",
        ));
    };
    if embargo.phase == "aborting" && embargo.claim_token.as_deref() != Some(cleanup_token.as_str())
    {
        audit(state, access, &app.id, "failed").await;
        return Err(ApiError::conflict_code(
            "transfer_d1_cleanup_pending",
            "the abort's stored claim token does not match this cleanup claim; the destination is preserved for inspection",
        ));
    }
    // Close the exact cleanup row now, before any destination phase change:
    // the token is the row's own `started_at`, and a failure leaves the phase
    // untouched so the same key can retry.
    let closed = sqlx::query(
        "UPDATE transfer_import SET status = 'failed', finished_at = ? \
         WHERE project_id = ? AND operation_key = ? AND status = 'cleanup' \
         AND started_at = ?",
    )
    .bind(crate::models::now_iso())
    .bind(&app.id)
    .bind(key)
    .bind(&cleanup_token)
    .execute(&state.pool)
    .await
    .map_err(db_internal)?;
    if closed.rows_affected() != 1 {
        audit(state, access, &app.id, "failed").await;
        return Err(ApiError::conflict_code(
            "transfer_d1_cleanup_pending",
            "the cleanup claim could not be closed exactly; no destination phase moved",
        ));
    }

    let phase = embargo.phase.clone();
    let destination = match phase.as_str() {
        // A scratch-only replay never deletes destination state by itself.
        // `aborting` is a destination abort that already owns the phase; it
        // continues only under its exact operation/claim/abort CAS.
        "quarantine" | "staging" | "staged" | "aborted" => Terminal::Settled,
        "aborting" => {
            let token = embargo.claim_token.clone().ok_or_else(|| {
                ApiError::conflict_code(
                    "transfer_claim_missing",
                    "the abort has no stored claim token; no cleanup is authorized",
                )
            })?;
            settle_attempt(state, app, key, &embargo.generation, &token).await?
        }
        other => Terminal::Unresolved(format!(
            "the destination embargo is {other:?}; its cleanup is not reachable here"
        )),
    };
    if let Terminal::NotOwner = destination {
        audit(state, access, &app.id, "denied").await;
        return Err(ApiError::conflict_code(
            "transfer_claim_lost",
            "the staging claim no longer owns this destination; nothing was cleared",
        ));
    }
    match destination {
        Terminal::Settled => {
            audit(state, access, &app.id, "failed").await;
            let message = match phase.as_str() {
                "aborting" | "aborted" => {
                    "detached D1 scratch and the destination abort are settled; delete this destination through the guarded exit and create it again"
                }
                "quarantine" => {
                    "detached D1 scratch is settled; the destination attempt was reset before any effect and can be deleted through the guarded exit"
                }
                "staging" => {
                    "detached D1 scratch is settled; the destination is still staging and must be resolved with /transfer/import/abandon before deletion"
                }
                "staged" => {
                    "detached D1 scratch is settled; the staged import is a completed copy and is not cleared automatically; use the release path, not the generic delete"
                }
                _ => {
                    "detached D1 scratch is settled; the destination phase is unchanged and this route will not dispose of it"
                }
            };
            Err(ApiError::conflict_code(
                "transfer_d1_cleanup_settled",
                message,
            ))
        }
        Terminal::Unresolved(reason) => {
            audit(state, access, &app.id, "failed").await;
            Err(unresolved_error(&reason))
        }
        Terminal::Unsettled(count) => {
            audit(state, access, &app.id, "denied").await;
            Err(unsettled_error(count))
        }
        Terminal::ScratchOwned => {
            audit(state, access, &app.id, "denied").await;
            Err(scratch_pending_error())
        }
        Terminal::NotOwner => unreachable!("not-owner already returned above"),
    }
}

/// Keep the operation resumable after a durable cleanup obligation: no
/// receipt, no permanent failure, and a retry with the same key may finish
/// the owned scratch cleanup. Token-fenced, so an old caller never closes a
/// newer claim.
async fn mark_cleanup(pool: &sqlx::SqlitePool, project_id: &str, key: &str, token: &str) -> bool {
    match sqlx::query(
        "UPDATE transfer_import SET status = 'cleanup', finished_at = NULL \
         WHERE project_id = ? AND operation_key = ? AND status = 'running' \
         AND started_at = ?",
    )
    .bind(project_id)
    .bind(key)
    .bind(token)
    .execute(pool)
    .await
    {
        Ok(done) if done.rows_affected() == 1 => true,
        Ok(_) => {
            // A replay of an already-marked cleanup row under this exact
            // token is the only accepted already-closed shape.
            matches!(
                sqlx::query_as::<_, (String, String)>(
                    "SELECT status, started_at FROM transfer_import \
                     WHERE project_id = ? AND operation_key = ?",
                )
                .bind(project_id)
                .bind(key)
                .fetch_optional(pool)
                .await,
                Ok(Some((status, started))) if status == "cleanup" && started == token
            )
        }
        Err(error) => {
            tracing::warn!(error = %error, project_id, "could not mark the cleanup claim");
            false
        }
    }
}

/// Install the project metadata (limits, edge policy, retention, operator env
/// and secret names) and mark the claim completed in one `BEGIN IMMEDIATE`
/// transaction. A lost claim writes nothing; a metadata table that filled
/// concurrently refuses instead of overwriting tenant data.
async fn complete(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    key: &str,
    token: &str,
    doc: &ProjectDoc,
    receipt: &ImportReceipt,
) -> Result<(), Failure> {
    let mut tx = authority::begin_immediate(pool)
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT status, started_at FROM transfer_import \
         WHERE project_id = ? AND operation_key = ?",
    )
    .bind(project_id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| Failure::Internal(error.into()))?;
    match row {
        Some((status, started_at)) if status == "running" && started_at == token => {}
        _ => return Err(Failure::ClaimLost),
    }
    // The embargo must still be staging under this exact claim. This is the
    // positive proof that the completion is the importer that staged the
    // bytes; a stale claim or an abort rolls the metadata commit back.
    let embargo: Option<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT phase, operation_key, claim_token, generation \
         FROM project_write_embargo WHERE app_id = ?",
    )
    .bind(project_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| Failure::Internal(error.into()))?;
    let Some((phase, operation_key, claim_token, generation)) = embargo else {
        return Err(Failure::ClaimLost);
    };
    if phase != "staging" || operation_key != key || claim_token.as_deref() != Some(token) {
        return Err(Failure::ClaimLost);
    }
    // The destination must still be held, and the full emptiness predicate
    // must still hold: a deploy, domain, preview, D1, event or other row that
    // appeared while the objects were installed must fail the import instead
    // of being overwritten by the metadata commit.
    let state_row: Option<(String,)> =
        sqlx::query_as("SELECT state FROM project_state WHERE app_id = ?")
            .bind(project_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| Failure::Internal(error.into()))?;
    if state_row
        .map(|(state,)| state)
        .unwrap_or_else(|| "active".into())
        != "held"
    {
        return Err(Failure::Conflict {
            code: "transfer_destination_not_held",
            message: "the destination project is no longer held".into(),
        });
    }
    let fenced: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM project_fence WHERE app_id = ? AND state <> 'resumed' LIMIT 1",
    )
    .bind(project_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| Failure::Internal(error.into()))?;
    if fenced.is_some() {
        return Err(Failure::Conflict {
            code: "transfer_destination_fenced",
            message: "a migration fence became live during the import; nothing was activated"
                .into(),
        });
    }
    // Every destination effect was cleared only by its own successful reply.
    // Any row still here is an ambiguous outcome: completion must not absorb
    // it into a committed receipt.
    let unresolved: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM project_data_intent WHERE app_id = ?")
            .bind(project_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| Failure::Internal(error.into()))?;
    if unresolved > 0 {
        return Err(Failure::Conflict {
            code: "transfer_claim_unsettled",
            message: format!(
                "{unresolved} destination effect(s) still have an unknown outcome; nothing was committed"
            ),
        });
    }
    for (reason, sql) in EMPTY_SQL {
        if *reason == "armed data intents" {
            continue;
        }
        let found: Option<i64> = sqlx::query_scalar(*sql)
            .bind(project_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| Failure::Internal(error.into()))?;
        if found.is_some() {
            return Err(Failure::Conflict {
                code: "transfer_destination_not_empty",
                message: format!("the destination project gained {reason} during the import"),
            });
        }
    }

    let limits = &doc.limits;
    db::set_app_limit(
        &mut *tx,
        &AppLimit {
            app_id: project_id.to_string(),
            client_rpm: limits.client_rpm,
            app_rpm: limits.app_rpm,
            memory_mb: limits.memory_mb,
            cpu_max_percent: limits.cpu_max_percent,
            pids_max: limits.pids_max,
            sleep_after_s: limits.sleep_after_s,
        },
    )
    .await
    .map_err(|error| Failure::Internal(error.into()))?;
    db::set_project_edge(
        &mut *tx,
        &ProjectEdge {
            app_id: project_id.to_string(),
            index_policy: limits.index_policy.clone(),
            monthly_cap: limits.monthly_cap,
            month_used: 0,
            month_window: db::current_month_window(),
            updated_at: crate::models::now_iso(),
        },
    )
    .await
    .map_err(|error| Failure::Internal(error.into()))?;
    sqlx::query(
        "INSERT INTO project_retention (app_id, log_retention_days, backups_keep, updated_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT (app_id) DO UPDATE SET log_retention_days = excluded.log_retention_days, \
         backups_keep = excluded.backups_keep, updated_at = excluded.updated_at",
    )
    .bind(project_id)
    .bind(limits.log_retention_days)
    .bind(limits.backups_keep)
    .bind(crate::models::now_iso())
    .execute(&mut *tx)
    .await
    .map_err(|error| Failure::Internal(error.into()))?;

    for record in &doc.env {
        if !record.source.is_empty() {
            // Runner-provisioned rows are re-minted by this instance on the
            // first deploy; copying a foreign value would hand the app a
            // credential the source runner still owns.
            continue;
        }
        sqlx::query(
            "INSERT INTO app_env (app_id, name, value, updated_at, source) \
             VALUES (?, ?, ?, ?, '')",
        )
        .bind(project_id)
        .bind(&record.name)
        .bind(&record.value)
        .bind(&record.updated_at)
        .execute(&mut *tx)
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    }
    for name in &doc.secrets.names {
        db::insert_secret_name(&mut *tx, db::SecretOwner::App, project_id, name)
            .await
            .map_err(|error| Failure::Internal(error.into()))?;
    }

    let json = serde_json::to_string(receipt).map_err(|error| Failure::Internal(error.into()))?;
    let mut hasher = Sha256::new();
    hasher.update(json.as_bytes());
    let receipt_sha256 = crate::replay_scenario::hex_digest(hasher.finalize().as_slice());
    let staged = crate::db::embargo::mark_staged_tx(
        &mut tx,
        project_id,
        &generation,
        key,
        token,
        &receipt.manifest_sha256,
        &receipt_sha256,
    )
    .await
    .map_err(|error| Failure::Internal(error.into()))?;
    if !staged {
        return Err(Failure::ClaimLost);
    }
    let done = sqlx::query(
        "UPDATE transfer_import SET status = 'completed', receipt = ?, finished_at = ? \
         WHERE project_id = ? AND operation_key = ? AND status = 'running' \
         AND started_at = ?",
    )
    .bind(json)
    .bind(crate::models::now_iso())
    .bind(project_id)
    .bind(key)
    .bind(token)
    .execute(&mut *tx)
    .await
    .map_err(|error| Failure::Internal(error.into()))?;
    if done.rows_affected() != 1 {
        return Err(Failure::ClaimLost);
    }
    tx.commit()
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    Ok(())
}

#[cfg(test)]
static CLEARED_APP_IDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn clear_was_called_for(app_id: &str) -> bool {
    CLEARED_APP_IDS
        .lock()
        .map(|ids| ids.iter().any(|id| id == app_id))
        .unwrap_or(false)
}

/// Clear the destination's portable state: its fleet prefix and its git
/// repository (objects, manifest, local mirror). Used after a failed install
/// and on abandon; a proven-clean stale resume never calls it.
///
/// Each deletion phase is one armed effect, and the row is cleared only after
/// that phase's own awaited call succeeded and the result was verified. A list,
/// a timeout or a lost acknowledgement never stands in for the delete reply:
/// the effect stays armed, `finish_abort` refuses, and the guarded delete stays
/// closed.
async fn clear_destination(
    state: &AppState,
    app: &App,
    generation: &str,
    claim_token: &str,
    abort_token: &str,
) -> Result<(), Failure> {
    #[cfg(test)]
    if let Ok(mut ids) = CLEARED_APP_IDS.lock() {
        ids.push(app.id.clone());
    }
    let (bucket, fleet_prefix) = split_fleet_bucket(&app.fleet_bucket)?;
    let fleet_prefix = fleet_prefix.trim_matches('/');
    if fleet_prefix.is_empty() {
        return Err(Failure::Internal(anyhow::anyhow!(
            "the destination fleet bucket names no prefix"
        )));
    }
    let fleet = arm_cleanup_effect(
        state,
        app,
        generation,
        claim_token,
        abort_token,
        "clear-fleet",
        crate::db::intent::Operation::Delete,
    )
    .await?;
    s3::s3_rm_prefix_verified(&state.config, bucket, &format!("{fleet_prefix}/"))
        .await
        .map_err(Failure::Internal)?;
    clear_effect(state, &fleet).await?;

    let git = arm_cleanup_effect(
        state,
        app,
        generation,
        claim_token,
        abort_token,
        "clear-git",
        crate::db::intent::Operation::Delete,
    )
    .await?;
    state
        .wal
        .purge(&app.slug)
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    // `purge` lists once and deletes; prove the outcome before acknowledging
    // the cleanup effect.
    let store = Store::new(
        state.config.s3_endpoint.clone(),
        bucket.to_string(),
        state.config.aws_region.clone(),
    );
    let keys = Keys::runner(&state.config);
    let git_prefix = format!("{}/", app.git_prefix.trim_matches('/'));
    let remaining = storage::list(&store, &keys, &git_prefix).await?;
    if !remaining.is_empty() {
        return Err(Failure::Internal(anyhow::anyhow!(
            "the destination git prefix still holds {} object(s)",
            remaining.len()
        )));
    }
    let mirror = crate::host::git_http::http_bare(&state.config, &app.slug);
    if mirror.exists() {
        return Err(Failure::Internal(anyhow::anyhow!(
            "the destination git mirror was not removed"
        )));
    }
    clear_effect(state, &git).await?;
    Ok(())
}

/// A fresh import requires no objects under the destination fleet or git
/// prefixes. The database half is checked inside the claim transaction.
async fn destination_storage_dirty(
    state: &AppState,
    app: &App,
) -> Result<Option<&'static str>, Failure> {
    let (bucket, fleet_prefix) = split_fleet_bucket(&app.fleet_bucket)?;
    let store = Store::new(
        state.config.s3_endpoint.clone(),
        bucket.to_string(),
        state.config.aws_region.clone(),
    );
    let keys = Keys::runner(&state.config);
    let fleet_prefix = format!("{}/", fleet_prefix.trim_matches('/'));
    if !storage::list(&store, &keys, &fleet_prefix)
        .await?
        .is_empty()
    {
        return Ok(Some("objects under its fleet prefix"));
    }
    let git_prefix = format!("{}/", app.git_prefix.trim_matches('/'));
    if !storage::list(&store, &keys, &git_prefix).await?.is_empty() {
        return Ok(Some("objects under its git prefix"));
    }
    Ok(None)
}

fn split_fleet_bucket(uri: &str) -> Result<(&str, &str), Failure> {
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
            "the destination fleet bucket names no bucket or prefix"
        )));
    }
    Ok((bucket, prefix))
}

/// Build the artifact reader from the explicit grant. The endpoint is
/// canonicalized (no userinfo/path/query/fragment), the prefix normalized,
/// and a partial credential is refused before any network call.
async fn build_source(config: &Config, source: &ImportSource) -> Result<ArtifactSource, Failure> {
    let endpoint = canonical_transfer_endpoint(&source.endpoint).map_err(|detail| {
        Failure::bad(
            "transfer_artifact_source_invalid",
            format!("source endpoint {detail}"),
        )
    })?;
    // The request names the endpoint, so it must be one the operator allows:
    // the runner's own configured store endpoints by default, more via
    // NOITE_TRANSFER_SOURCE_HOSTS. An arbitrary host is refused before DNS or
    // any credentialed request, which is the SSRF boundary for this route.
    let (host, port) = endpoint_host_port(&endpoint).ok_or_else(|| {
        Failure::bad(
            "transfer_artifact_source_invalid",
            "source endpoint names no host and port",
        )
    })?;
    if !transfer_source_host_allowed(config, &host, port) {
        return Err(Failure::bad(
            "transfer_artifact_source_invalid",
            format!(
                "source endpoint {host}:{port} is not an allowed artifact host; add it to NOITE_TRANSFER_SOURCE_HOSTS"
            ),
        ));
    }
    let store = pinned_source_store(config, &endpoint, &host, port).await?;
    let bucket = source.bucket.trim();
    if bucket.is_empty()
        || bucket.len() > 255
        || bucket.contains('/')
        || bucket.chars().any(char::is_control)
    {
        return Err(Failure::bad(
            "transfer_artifact_source_invalid",
            "source bucket is not a valid bucket name",
        ));
    }
    let root = normalize_prefix(source.prefix.as_deref()).map_err(|error| {
        Failure::bad(
            "transfer_artifact_source_invalid",
            format!("source prefix {error}"),
        )
    })?;
    let region = source
        .region
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(&config.aws_region);
    if region.len() > 64 || region.chars().any(char::is_control) {
        return Err(Failure::bad(
            "transfer_artifact_source_invalid",
            "source region is not a bounded string",
        ));
    }
    if source.access_key_id.trim().is_empty() || source.secret_access_key.is_empty() {
        return Err(Failure::bad(
            "transfer_artifact_source_invalid",
            "source credentials are incomplete",
        ));
    }
    Ok(ArtifactSource {
        store: store.with_bucket_region(bucket.to_string(), region.to_string()),
        keys: Keys {
            access_key_id: source.access_key_id.clone(),
            secret_access_key: source.secret_access_key.clone(),
            session_token: source.session_token.clone(),
        },
        root,
    })
}

/// Resolve the allowlisted source host once and pin the store's client to
/// that address, so the credentialed request cannot be re-pointed by a second
/// DNS answer. Only explicitly allowlisted hosts reach this point; a resolved
/// loopback/link-local/metadata address is refused unless the host is one of
/// the runner's own configured endpoints or an IP literal.
async fn pinned_source_store(
    config: &Config,
    endpoint: &str,
    host: &str,
    port: u16,
) -> Result<Store, Failure> {
    let bare = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    if bare.parse::<IpAddr>().is_ok() {
        return Ok(Store::new(endpoint, "", ""));
    }
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((bare, port))
        .await
        .map_err(|error| {
            Failure::Internal(anyhow::anyhow!(
                "could not resolve the artifact source host: {error}"
            ))
        })?
        .collect();
    let address = *addresses.first().ok_or_else(|| {
        Failure::bad(
            "transfer_artifact_source_invalid",
            "source host resolves to no address",
        )
    })?;
    if forbidden_source_address(address.ip()) && !transfer_source_is_configured(config, host, port)
    {
        return Err(Failure::bad(
            "transfer_artifact_source_invalid",
            format!(
                "source host {host} resolves to {address}, a loopback/link-local/metadata address; list its IP literal in NOITE_TRANSFER_SOURCE_HOSTS to allow it"
            ),
        ));
    }
    Store::pinned(endpoint, "", "", bare, address).ok_or_else(|| {
        Failure::Internal(anyhow::anyhow!(
            "could not build the pinned artifact source client"
        ))
    })
}

/// Address classes an allowlisted hostname may not resolve to (a DNS rebind
/// to localhost or a cloud metadata service). Private RFC1918 space stays
/// allowed: the bundled store's `rustfs` resolves there on the compose
/// network.
fn forbidden_source_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(address) => {
            address.is_loopback()
                || address.is_link_local()
                || address.is_unspecified()
                || address.is_multicast()
                || address.is_broadcast()
        }
        IpAddr::V6(address) => {
            address.is_loopback()
                || address.is_unspecified()
                || address.is_multicast()
                || address.is_unicast_link_local()
                || address.to_ipv4_mapped().is_some_and(|mapped| {
                    mapped.is_loopback()
                        || mapped.is_link_local()
                        || mapped.is_unspecified()
                        || mapped.is_multicast()
                        || mapped.is_broadcast()
                })
        }
    }
}

/// Check the spool volume has room for the artifact before downloading it.
/// Refusing early is the only way to avoid a half-spooled artifact filling
/// the runner's work volume.
fn ensure_spool_capacity(root: &Path, bytes: u64) -> Result<(), Failure> {
    let required = bytes.saturating_add(SPOOL_HEADROOM_BYTES);
    let available = available_bytes(root).map_err(|error| {
        Failure::Internal(anyhow::anyhow!(
            "could not read the spool volume's free space: {error}"
        ))
    })?;
    if required > available {
        return Err(Failure::Conflict {
            code: "transfer_import_spool_full",
            message: format!(
                "the artifact needs {required} bytes but the runner's work volume has {available} free"
            ),
        });
    }
    Ok(())
}

fn available_bytes(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has a NUL"))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a valid NUL-terminated string and `stat` is a live,
    // writable `statvfs` for the duration of the call.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

/// Remove `transfer/import-*` spool directories no live import can own. Age,
/// not a lock, is the test: the mtime advances as objects spool, and the
/// import deadline is capped below [`ORPHAN_SPOOL_SECS`].
pub async fn sweep_orphaned_spools(config: &Config) -> usize {
    let root = exec::work_root(config).join(SPOOL_DIR);
    let Ok(mut entries) = tokio::fs::read_dir(&root).await else {
        return 0;
    };
    let now = SystemTime::now();
    let mut swept = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("import-") {
            continue;
        }
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let old = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age.as_secs() > ORPHAN_SPOOL_SECS);
        if old && tokio::fs::remove_dir_all(entry.path()).await.is_ok() {
            swept += 1;
        }
    }
    swept
}

/// Reading the artifact from this runner's own store at an overlapping prefix
/// would consume live data instead of an immutable artifact, and the importer
/// would be reading its own writes. Refuse the overlap explicitly; a distinct
/// prefix in the same bucket is a legitimate on-box migration artifact.
fn source_overlaps_destination(config: &Config, app: &App, source: &ArtifactSource) -> bool {
    let same_endpoint = [
        config.s3_endpoint.as_str(),
        config.s3_endpoint_as_configured.as_str(),
        config.s3_public_endpoint.as_str(),
    ]
    .iter()
    .any(|endpoint| storage::endpoint_matches(endpoint, &source.store.endpoint));
    if !same_endpoint {
        return false;
    }
    let Ok((bucket, fleet_prefix)) = split_fleet_bucket(&app.fleet_bucket) else {
        return true;
    };
    if source.store.bucket != bucket {
        return false;
    }
    let fleet_prefix = fleet_prefix.trim_matches('/');
    let git_prefix = app.git_prefix.trim_matches('/');
    overlaps(&source.root, fleet_prefix) || overlaps(&source.root, git_prefix)
}

fn overlaps(a: &str, b: &str) -> bool {
    let a = a.trim_matches('/');
    let b = b.trim_matches('/');
    if a.is_empty() || b.is_empty() {
        return true;
    }
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

fn body_hash(project_id: &str, source: &ArtifactSource, receipt: &ExportReceipt) -> String {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Hashed<'a> {
        project_id: &'a str,
        endpoint: &'a str,
        bucket: &'a str,
        root: &'a str,
        receipt: &'a ExportReceipt,
    }
    let bytes = serde_json::to_vec(&Hashed {
        project_id,
        endpoint: &source.store.endpoint,
        bucket: &source.store.bucket,
        root: &source.root,
        receipt,
    })
    .unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn auditable_own_project(access: &Access, project: &str) -> bool {
    match &access.resource {
        authority::Resource::Instance => true,
        authority::Resource::Project { project_id } => project_id == project,
        authority::Resource::Target { project_id, .. } => project_id == project,
    }
}

async fn audit(state: &AppState, access: &Access, project_id: &str, outcome: &str) {
    if let Err(error) = authority::write_audit(
        &state.pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "transfer.import".to_string(),
            project_id: Some(project_id.to_string()),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(error = %format!("{error:#}"), "transfer import audit append failed");
    }
}

fn db_internal(error: sqlx::Error) -> ApiError {
    tracing::warn!(error = %format!("{error:#}"), "transfer import datastore read failed");
    ApiError::internal("runner could not read the import state")
}

fn api_internal(error: std::io::Error) -> ApiError {
    tracing::warn!(error = %format!("{error:#}"), "transfer import spool failed");
    ApiError::internal("runner could not create the transfer spool")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use futures::future::BoxFuture;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::Resource;
    use crate::config::{TransferDestination, TransferScratch, TransferSourceHost};
    use crate::host::credentials::{CredentialProvider, Credentials, MintedKey};
    use crate::models::{AppStatus, EnvSource};
    use crate::testutil::{
        s3_object_headers, seed_s3_object_bytes_with_headers, seed_s3_object_with_headers,
        spawn_stateful_s3_stub,
    };

    type Objects = Arc<Mutex<BTreeMap<String, String>>>;

    #[derive(Default)]
    struct TestProviderState {
        minted: Vec<(String, String)>,
        revoked: Vec<String>,
        next: u64,
    }

    #[derive(Clone, Default)]
    struct TestProvider {
        state: Arc<Mutex<TestProviderState>>,
    }

    impl TestProvider {
        fn minted(&self) -> Vec<(String, String)> {
            self.state.lock().unwrap().minted.clone()
        }

        fn revoked(&self) -> Vec<String> {
            self.state.lock().unwrap().revoked.clone()
        }
    }

    impl CredentialProvider for TestProvider {
        fn name(&self) -> &'static str {
            "test"
        }

        fn install_tag(&self) -> &str {
            "test-tag"
        }

        fn mint<'a>(
            &'a self,
            bucket: &'a str,
            prefix: &'a str,
        ) -> BoxFuture<'a, anyhow::Result<MintedKey>> {
            Box::pin(async move {
                let mut state = self.state.lock().unwrap();
                state.next += 1;
                let n = state.next;
                state.minted.push((bucket.to_string(), prefix.to_string()));
                Ok(MintedKey {
                    handle: format!("scratch-{n}"),
                    access_key: format!("AK-{n}"),
                    secret_key: format!("SK-{n}"),
                    session_token: None,
                })
            })
        }

        fn revoke<'a>(&'a self, handle: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
            let handle = handle.to_string();
            Box::pin(async move {
                self.state.lock().unwrap().revoked.push(handle);
                Ok(())
            })
        }

        fn manages(&self, handle: &str) -> bool {
            handle.starts_with("scratch-")
        }

        fn list_managed<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
            Box::pin(async move { Ok(Vec::new()) })
        }
    }

    const ARTIFACT_ROOT: &str = "exports/shop";
    const CELL_BODY: &str = "ltx-one";
    const D1_BODY: &str = "d1-ltx";
    const R2_BODY: &str = "png-bytes";
    const KV_BODY: &str = "kv-one";
    const KV_V2_BODY: &str = "kv-two";

    async fn grant(
        h: &Harness,
        scopes: &[&str],
        resource_type: &str,
        project_id: Option<&str>,
    ) -> String {
        let token = crate::authority::mint_bearer();
        let now = crate::models::now_iso();
        let principal = format!("agent-{}", crate::models::new_id());
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES (?, 'agent', ?)")
            .bind(&principal)
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, project_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(format!("grant-{}", crate::models::new_id()))
        .bind(&principal)
        .bind(crate::authority::bearer_digest(&token))
        .bind(serde_json::to_string(scopes).unwrap())
        .bind(resource_type)
        .bind(project_id)
        .bind(now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        token
    }

    async fn post(
        h: &Harness,
        path: &str,
        token: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = h
            .router
            .clone()
            .oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn artifact_harness() -> (Harness, String, Objects) {
        let (endpoint, objects) = spawn_stateful_s3_stub().await;
        let ep = endpoint.clone();
        let h = Harness::with_config(move |cfg| {
            cfg.transfer_destination = Some(TransferDestination {
                endpoint: ep,
                access_key_id: "dest-key".into(),
                secret_access_key: "dest-secret".into(),
                session_token: None,
                region: "us-east-1".into(),
            });
        })
        .await;
        (h, endpoint, objects)
    }

    fn seed(objects: &Objects, key: &str, body: &str, headers: &[(&str, &str)]) {
        seed_s3_object_with_headers(objects, key, body, headers);
    }

    fn stub_object(objects: &Objects, key: &str) -> Option<String> {
        objects.lock().unwrap().get(key).cloned()
    }

    fn git(h: &Harness, cwd: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "Noite")
            .env("GIT_AUTHOR_EMAIL", "noite@example.invalid")
            .env("GIT_COMMITTER_NAME", "Noite")
            .env("GIT_COMMITTER_EMAIL", "noite@example.invalid")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = h;
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    async fn seed_git(h: &Harness, app: &App) -> String {
        let bare = crate::host::git_http::http_bare(&h.state.config, &app.slug);
        std::fs::create_dir_all(bare.parent().expect("mirror parent")).unwrap();
        let empty = h.dir.join("git-empty");
        std::fs::create_dir_all(&empty).unwrap();
        git(
            h,
            &empty,
            &[
                "init",
                "--bare",
                "-q",
                "--initial-branch=main",
                bare.to_str().unwrap(),
            ],
        );
        let work = h.dir.join("git-work");
        std::fs::create_dir_all(&work).unwrap();
        git(h, &work, &["init", "-q", "--initial-branch=main"]);
        std::fs::write(work.join("a.txt"), "a\n").unwrap();
        git(h, &work, &["add", "-A"]);
        git(h, &work, &["commit", "-qm", "init"]);
        let sha = git(h, &work, &["rev-parse", "HEAD"]);
        git(
            h,
            &work,
            &[
                "push",
                "-q",
                bare.to_str().unwrap(),
                "+refs/heads/main:refs/heads/main",
            ],
        );
        sha
    }

    async fn stage_embargo(h: &Harness, dest: &App, operation_key: &str, claim_token: &str) {
        sqlx::query(
            "UPDATE project_write_embargo SET phase = 'staging', operation_key = ?, \
             claim_token = ?, updated_at = ? WHERE app_id = ?",
        )
        .bind(operation_key)
        .bind(claim_token)
        .bind(crate::models::now_iso())
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .expect("stage embargo");
    }

    async fn reset_quarantine(h: &Harness, dest: &App, operation_key: &str) {
        sqlx::query(
            "UPDATE project_write_embargo SET phase = 'quarantine', operation_key = ?, \
             claim_token = NULL, staged_sha = NULL, staged_receipt_sha256 = NULL, \
             abort_token = NULL, updated_at = ? WHERE app_id = ?",
        )
        .bind(operation_key)
        .bind(crate::models::now_iso())
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .expect("reset embargo");
    }

    async fn quarantine(h: &Harness, dest: &App, operation_key: &str) {
        sqlx::query(
            "INSERT INTO project_write_embargo \
             (app_id, kind, generation, operation_key, phase, created_at, updated_at) \
             VALUES (?, 'transfer_destination', ?, ?, 'quarantine', ?, ?)",
        )
        .bind(&dest.id)
        .bind(format!("gen-{}", crate::models::new_id()))
        .bind(operation_key)
        .bind(crate::models::now_iso())
        .bind(crate::models::now_iso())
        .execute(&h.state.pool)
        .await
        .expect("seed quarantine embargo");
    }

    async fn certified_fence(h: &Harness, app: &App, fence_id: &str) {
        let begun = crate::db::fence::begin(&h.state.pool, &app.id, fence_id, fence_id, "svc")
            .await
            .expect("begin fence");
        let _ = begun;
        crate::db::fence::mark_quiesced(&h.state.pool, &app.id, fence_id, "test certified")
            .await
            .unwrap()
            .expect("certified transition");
    }

    async fn seed_source_on(h: &Harness, objects: &Objects) -> (App, String) {
        let app = h.seed_app("shop").await;
        sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
            .bind(
                json!({"d1_databases": [{"binding": "DB", "database_name": "shop-db"}]})
                    .to_string(),
            )
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .unwrap();

        let octet = [("content-type", "application/octet-stream")];
        seed(
            objects,
            "fleets/shop/cells/cell-a/own.json",
            r#"{"node":"node-1","epoch":7}"#,
            &[("content-type", "application/json")],
        );
        seed(
            objects,
            "fleets/shop/cells/cell-a/state/00000001.sst",
            CELL_BODY,
            &octet,
        );
        seed(objects, "fleets/shop/r2/assets/logo.png", R2_BODY, &octet);
        seed(objects, "fleets/shop/kv/blobs/ab12", KV_BODY, &octet);
        seed(
            objects,
            "fleets/shop/kv/blobs-v2/e7/ab12",
            KV_V2_BODY,
            &octet,
        );

        crate::db::set_env(&h.state.pool, &app.id, "PUBLIC_URL", "https://shop.test")
            .await
            .unwrap();
        crate::db::set_provisioned(
            &h.state.pool,
            &app.id,
            "BETTER_AUTH_SECRET",
            "",
            EnvSource::AuthDefault,
        )
        .await
        .unwrap();
        crate::service::env::set_secret(
            &h.state,
            crate::db::SecretOwner::App,
            &app.id,
            "API_KEY",
            "super-secret",
        )
        .await
        .unwrap();
        crate::db::set_app_limit(
            &h.state.pool,
            &AppLimit {
                app_id: app.id.clone(),
                client_rpm: Some(60),
                app_rpm: None,
                memory_mb: Some(256),
                cpu_max_percent: None,
                pids_max: None,
                sleep_after_s: Some(0),
            },
        )
        .await
        .unwrap();
        crate::db::set_project_edge(
            &h.state.pool,
            &ProjectEdge {
                app_id: app.id.clone(),
                index_policy: "noindex".into(),
                monthly_cap: Some(5000),
                month_used: 42,
                month_window: crate::db::current_month_window(),
                updated_at: crate::models::now_iso(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO project_retention (app_id, log_retention_days, backups_keep, updated_at) \
             VALUES (?, 7, 7, ?)",
        )
        .bind(&app.id)
        .bind(crate::models::now_iso())
        .execute(&h.state.pool)
        .await
        .unwrap();
        crate::db::set_project_state(&h.state.pool, &app.id, "held", "test")
            .await
            .unwrap();
        certified_fence(h, &app, "fence-1").await;
        let sha = seed_git(h, &app).await;
        (app, sha)
    }

    async fn export_fixture(
        h: &Harness,
        endpoint: &str,
        objects: &Objects,
    ) -> (Value, App, String) {
        export_fixture_on(h, endpoint, objects, &h.s3_objects).await
    }

    async fn export_fixture_on(
        h: &Harness,
        endpoint: &str,
        objects: &Objects,
        source_objects: &Objects,
    ) -> (Value, App, String) {
        let (source, sha) = seed_source_on(h, source_objects).await;
        let instance = grant(h, &["instance:state"], "instance", None).await;
        let body = json!({
            "operationKey": "export-1",
            "fenceId": "fence-1",
            "destination": {"endpoint": endpoint, "bucket": "artifact", "prefix": ARTIFACT_ROOT}
        });
        let (status, receipt) = post(
            h,
            &format!("/api/v1/projects/{}/transfer/export", source.id),
            Some(&instance),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        assert!(!objects.lock().unwrap().is_empty(), "artifact was written");

        // Move the slug to a fresh destination on the same runner: the
        // exporter's artifact is the only copy of the source's data.
        sqlx::query("DELETE FROM app WHERE id = ?")
            .bind(&source.id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        crate::host::s3::s3_rm_prefix(&h.state.config, "noite", "fleets/shop/")
            .await
            .unwrap();
        h.state.wal.purge("shop").await.unwrap();
        let dest = h.seed_app("shop").await;
        crate::db::set_project_state(&h.state.pool, &dest.id, "held", "test")
            .await
            .unwrap();
        quarantine(h, &dest, "import-1").await;
        (receipt, dest, sha)
    }

    fn import_body(endpoint: &str, receipt: &Value) -> Value {
        json!({
            "operationKey": "import-1",
            "receipt": receipt,
            "source": {
                "endpoint": endpoint,
                "bucket": "artifact",
                "prefix": ARTIFACT_ROOT,
                "accessKeyId": "source-key",
                "secretAccessKey": "source-secret"
            }
        })
    }

    async fn import_hash(h: &Harness, dest: &App, body: &Value) -> String {
        let body: ImportBody = serde_json::from_value(body.clone()).unwrap();
        let source = build_source(&h.state.config, &body.source).await.unwrap();
        body_hash(&dest.id, &source, &body.receipt)
    }

    async fn call_import(h: &Harness, token: &str, dest: &App, body: Value) -> (StatusCode, Value) {
        if let Some(key) = body.get("operationKey").and_then(Value::as_str) {
            // Tests may choose a different first-import key; a real caller
            // would have supplied it to create's writeEmbargo. A destination
            // already past quarantine keeps its original operation binding.
            let _ = sqlx::query(
                "UPDATE project_write_embargo SET operation_key = ? \
                 WHERE app_id = ? AND phase = 'quarantine'",
            )
            .bind(key)
            .bind(&dest.id)
            .execute(&h.state.pool)
            .await;
        }
        post(
            h,
            &format!("/api/v1/projects/{}/transfer/import", dest.id),
            Some(token),
            body,
        )
        .await
    }

    fn artifact_manifest(objects: &Objects) -> Value {
        let key = format!("{ARTIFACT_ROOT}/manifest.json");
        serde_json::from_str(&stub_object(objects, &key).expect("manifest")).unwrap()
    }

    /// Rewrite the artifact manifest and reseal the receipt's manifest
    /// metadata, so a test can exercise a verifier guard that the exporter
    /// itself never violates.
    fn rewrite_manifest(
        objects: &Objects,
        receipt: &mut Value,
        mutate: impl FnOnce(&mut Value),
    ) -> Value {
        let mut manifest = artifact_manifest(objects);
        mutate(&mut manifest);
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        seed(
            objects,
            &format!("{ARTIFACT_ROOT}/manifest.json"),
            std::str::from_utf8(&bytes).unwrap(),
            &[
                ("content-type", "application/json"),
                ("x-amz-meta-noite-kind", "manifest"),
            ],
        );
        receipt["manifestSha256"] = json!(storage::sha256_hex(&bytes));
        receipt["manifestSize"] = json!(bytes.len() as u64);
        manifest
    }

    /// Add a real (byte-valid) D1 cell to an exported fixture: the source
    /// declaration was already in the manifest, this makes it materialized so
    /// the import must run the detached verifier.
    fn materialize_d1(artifacts: &Objects, receipt: &mut Value) -> String {
        let cell = crate::service::transfer::d1_cell_scope("shop-db");
        let owner = r#"{"node":"","epoch":3}"#;
        let owner_key = format!("{ARTIFACT_ROOT}/fleets/shop/cells/{cell}/own.json");
        let ltx_key = format!("{ARTIFACT_ROOT}/fleets/shop/cells/{cell}/ltx/00000002.sst");
        seed(
            artifacts,
            &owner_key,
            owner,
            &[("content-type", "application/json")],
        );
        seed(
            artifacts,
            &ltx_key,
            D1_BODY,
            &[("content-type", "application/octet-stream")],
        );
        let owner_sha = storage::sha256_hex(owner.as_bytes());
        let ltx_sha = storage::sha256_hex(D1_BODY.as_bytes());
        let source_owner = format!("fleets/shop/cells/{cell}/own.json");
        let source_ltx = format!("fleets/shop/cells/{cell}/ltx/00000002.sst");
        let manifest = rewrite_manifest(artifacts, receipt, |manifest| {
            let objects = manifest["objects"].as_array_mut().unwrap();
            objects.push(json!({
                "kind": "owner",
                "sourceKey": source_owner,
                "key": owner_key,
                "size": owner.len(),
                "sha256": owner_sha,
                "headers": {"content-type": "application/json"},
            }));
            objects.push(json!({
                "kind": "cell",
                "sourceKey": source_ltx,
                "key": ltx_key,
                "size": D1_BODY.len(),
                "sha256": ltx_sha,
                "headers": {"content-type": "application/octet-stream"},
            }));
            let count = objects.len();
            let bytes: u64 = objects
                .iter()
                .map(|entry| entry["size"].as_u64().unwrap())
                .sum();
            manifest["counts"]["objects"] = json!(count);
            manifest["counts"]["bytes"] = json!(bytes);
            manifest["cells"]
                .as_array_mut()
                .unwrap()
                .push(json!({"cell": cell, "node": "node-2", "epoch": 3}));
        });
        receipt["cells"] = manifest["cells"].clone();
        receipt["objects"] = manifest["counts"]["objects"].clone();
        receipt["bytes"] = manifest["counts"]["bytes"].clone();
        cell
    }

    fn fleet_keys(h: &Harness) -> Vec<String> {
        fleet_keys_in(&h.s3_objects)
    }

    fn fleet_keys_in(objects: &Objects) -> Vec<String> {
        let map = objects.lock().unwrap();
        let mut keys: Vec<String> = map
            .keys()
            .filter(|key| key.starts_with("fleets/shop/"))
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    #[tokio::test]
    async fn import_installs_the_verified_artifact_and_leaves_the_project_held() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, source_sha) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let (status, imported) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::OK, "{imported}");

        assert_eq!(imported["operationKey"], "import-1");
        assert_eq!(imported["projectId"], json!(dest.id));
        assert_eq!(imported["state"], "held");
        assert_eq!(imported["secretsRequired"], json!(["API_KEY"]));
        assert_eq!(imported["env"], json!(["PUBLIC_URL"]));
        assert!(imported["git"]["refs"]["refs/heads/main"].is_string());

        let d1_cell = crate::service::transfer::d1_cell_scope("shop-db");
        let inst = |key: &str| stub_object(&h.s3_objects, &format!("fleets/shop/{key}"));
        assert_eq!(
            inst("cells/cell-a/state/00000001.sst").as_deref(),
            Some(CELL_BODY)
        );
        // The fixture declares `shop-db` but never materialized it: an empty
        // declaration is created at the destination without scratch config.
        assert!(inst(&format!("cells/{d1_cell}/own.json")).is_none());
        assert!(inst(&format!("cells/{d1_cell}/state/00000002.sst")).is_none());
        assert_eq!(inst("r2/assets/logo.png").as_deref(), Some(R2_BODY));
        assert_eq!(inst("kv/blobs/ab12").as_deref(), Some(KV_BODY));
        assert_eq!(inst("kv/blobs-v2/e7/ab12").as_deref(), Some(KV_V2_BODY));
        // Blank owner records at the source epoch: the destination claims its
        // own node, and the source owner record never round-trips.
        let owner: Value = serde_json::from_str(&inst("cells/cell-a/own.json").unwrap()).unwrap();
        assert_eq!(owner, json!({"node": "", "epoch": 7}));
        assert!(fleet_keys(&h).iter().all(|key| !key.contains("/wake/")));

        // Metadata: limits/edge/retention, operator env, secret names only.
        let limits = crate::service::limits::get(&h.state, &dest.id)
            .await
            .unwrap();
        assert_eq!(limits.client_rpm, Some(60));
        assert_eq!(limits.memory_mb, Some(256));
        assert_eq!(limits.sleep_after_s, Some(0));
        assert_eq!(limits.index_policy, "noindex");
        assert_eq!(limits.monthly_cap, Some(5000));
        assert_eq!(limits.log_retention_days, Some(7));
        assert_eq!(limits.backups_keep, Some(7));
        let env = crate::db::list_env(&h.state.pool, &dest.id).await.unwrap();
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].name, "PUBLIC_URL");
        assert_eq!(env[0].value, "https://shop.test");
        let secrets =
            crate::db::list_sealed_env(&h.state.pool, crate::db::SecretOwner::App, &dest.id)
                .await
                .unwrap();
        assert_eq!(secrets.len(), 1);
        assert_eq!(secrets[0].name, "API_KEY");
        assert!(secrets[0].is_name_only());
        let listed = crate::service::env::list(&h.state, &dest.id).await.unwrap();
        assert_eq!(listed.len(), 2, "masked secret is visible beside the env");
        let masked = listed.iter().find(|row| row.name == "API_KEY").unwrap();
        assert!(masked.secret);
        assert_eq!(masked.value, "");
        let error = crate::service::env::tenant_env_resolved_parts(
            &h.state.pool,
            h.state.config.master_key.as_ref(),
            &dest.id,
        )
        .await
        .expect_err("an imported name-only secret fails the deploy inject");
        assert!(
            error.to_string().contains("imported without a value"),
            "{error}"
        );

        // Git: the manifest refs and HEAD are installed.
        let mirror = h.state.wal.ensure_synced("shop").await.unwrap();
        let refs = git_refs(&mirror).await.unwrap();
        assert_eq!(refs["refs/heads/main"], source_sha);
        assert_eq!(
            head_sha(&mirror).await.unwrap().as_deref(),
            Some(source_sha.as_str())
        );

        // Still held, never activated, and no serving/route state was added:
        // no deploy row and no fleet. The tip watcher must not start one.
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
        assert!(
            !crate::host::supervisor::has_process(&h.state.procs, "shop").await,
            "an import never starts a fleet"
        );
        assert_eq!(
            crate::db::get_app(&h.state.pool, &dest.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            AppStatus::Provisioned
        );
    }

    #[tokio::test]
    async fn replay_returns_the_stored_receipt_without_writing() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let (status, first) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let before = h.s3_objects.lock().unwrap().clone();
        let (status, second) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(first, second);
        assert_eq!(
            before,
            *h.s3_objects.lock().unwrap(),
            "a replay writes nothing"
        );
    }

    #[tokio::test]
    async fn refuses_missing_scopes_and_a_non_held_destination() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let body = import_body(&endpoint, &receipt);

        let (status, _) = call_import(&h, "no-such-token", &dest, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let reader = grant(&h, &["project:read"], "project", Some(&dest.id)).await;
        let (status, _) = call_import(&h, &reader, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let other = grant(&h, &["project:deploy"], "project", Some("other-project")).await;
        let (status, _) = call_import(&h, &other, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        crate::db::set_project_state(&h.state.pool, &dest.id, "active", "test")
            .await
            .unwrap();
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let (status, error) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_destination_not_held");
        assert!(fleet_keys(&h).is_empty());
    }

    #[tokio::test]
    async fn refuses_a_dirty_destination_atomically() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        // Raw row: the guarded writer correctly refuses an embargoed
        // destination, so this test seeds the dirty state below that gate.
        sqlx::query("INSERT INTO app_env (app_id, name, value, updated_at, source) VALUES (?, 'EXISTING', '1', ?, '')")
            .bind(&dest.id)
            .bind(crate::models::now_iso())
            .execute(&h.state.pool)
            .await
            .unwrap();
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let (status, error) =
            call_import(&h, &token, &dest, import_body(&endpoint, &receipt)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_destination_not_empty");
        // Nothing was installed and the key was left unused (no failed row).
        assert!(fleet_keys(&h).is_empty());
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM transfer_import WHERE project_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn an_import_without_an_embargo_is_refused_before_any_effect() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        sqlx::query("DELETE FROM project_write_embargo WHERE app_id = ?")
            .bind(&dest.id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let (status, error) = post(
            &h,
            &format!("/api/v1/projects/{}/transfer/import", dest.id),
            Some(&token),
            import_body(&endpoint, &receipt),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(
            error["code"], "transfer_destination_embargo_missing",
            "{error}"
        );
        assert!(fleet_keys(&h).is_empty(), "no destination write ran");
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM transfer_import WHERE project_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(rows, 0, "the refused claim left no row");
    }

    #[tokio::test]
    async fn an_import_for_another_operation_is_refused_before_any_effect() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let mut body = import_body(&endpoint, &receipt);
        body["operationKey"] = json!("someone-else");
        let (status, error) = post(
            &h,
            &format!("/api/v1/projects/{}/transfer/import", dest.id),
            Some(&token),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_destination_embargoed", "{error}");
        assert!(fleet_keys(&h).is_empty(), "no destination write ran");
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM transfer_import WHERE project_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(rows, 0, "the refused claim left no row");
    }

    #[tokio::test]
    async fn a_quarantine_destination_has_a_guarded_delete_exit() {
        let (h, endpoint, _artifacts) = artifact_harness().await;
        let objects = h.s3_objects.clone();
        let (_, dest, _) = export_fixture(&h, &endpoint, &objects).await;
        let token = grant(&h, &["instance:projects"], "instance", None).await;
        let request = Request::delete(format!("/api/v1/projects/{}", dest.id))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = h.router.clone().oneshot(request).await.unwrap();
        assert!(
            response.status().is_success(),
            "a quarantine destination must not dead-end: {}",
            response.status()
        );
        assert!(
            crate::db::get_app(&h.state.pool, &dest.id)
                .await
                .unwrap()
                .is_none(),
            "the guarded delete removed the never-imported destination"
        );
    }

    #[tokio::test]
    async fn refuses_a_bad_receipt_and_tampered_object_bodies() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;

        let mut body = import_body(&endpoint, &receipt);
        body["operationKey"] = json!("import-bad-receipt");
        body["receipt"]["manifestSha256"] = json!("0".repeat(64));
        let (status, error) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_receipt_invalid");
        assert!(fleet_keys(&h).is_empty());

        // A body that no longer hashes to the manifest's digest.
        seed(
            &artifacts,
            &format!("{ARTIFACT_ROOT}/fleets/shop/cells/cell-a/state/00000001.sst"),
            "tampered",
            &[("content-type", "application/octet-stream")],
        );
        let mut tampered = import_body(&endpoint, &receipt);
        tampered["operationKey"] = json!("import-tampered");
        reset_quarantine(&h, &dest, "import-tampered").await;
        let (status, error) = call_import(&h, &token, &dest, tampered).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_object_mismatch");
        assert!(fleet_keys(&h).is_empty());
        assert!(h.state.wal.read_manifest("shop").await.unwrap().is_none());
    }

    #[test]
    fn d1_operation_id_is_stable_path_safe_and_project_scoped() {
        let id = d1_operation_id("app-1", "Import Key/../x");
        assert_eq!(id, d1_operation_id("app-1", "Import Key/../x"));
        assert_ne!(id, d1_operation_id("app-2", "Import Key/../x"));
        assert_ne!(id, d1_operation_id("app-1", "Import Key/../y"));
        assert!(id.len() <= 64, "{id}");
        assert!(id.starts_with("d1-"), "{id}");
        assert!(
            id[3..]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{id}"
        );
    }

    #[tokio::test]
    async fn materialized_d1_refuses_without_scratch_before_destination_contact() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (mut receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        materialize_d1(&artifacts, &mut receipt);
        assert!(
            h.state.config.transfer_scratch.is_none(),
            "the default test config has no scratch grant"
        );
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let (status, error) =
            call_import(&h, &token, &dest, import_body(&endpoint, &receipt)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_scratch_not_configured");
        assert!(
            fleet_keys(&h).is_empty(),
            "the destination was never contacted"
        );
        assert!(h.state.wal.read_manifest("shop").await.unwrap().is_none());
        let claims: i64 =
            sqlx::query_scalar("SELECT count(*) FROM transfer_import WHERE project_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(claims, 0, "a pre-effect failure leaves the key unused");
        let phase: (String,) =
            sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "quarantine");
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &dest.id)
                .await
                .unwrap(),
            "held"
        );
    }

    #[tokio::test]
    async fn a_versioned_scratch_bucket_is_refused_before_destination_contact() {
        let (endpoint, artifacts) = spawn_stateful_s3_stub().await;
        let ep = endpoint.clone();
        let provider = TestProvider::default();
        let provider_cfg = provider.clone();
        let h = Harness::with_config(move |cfg| {
            cfg.s3_endpoint = ep.clone();
            cfg.s3_public_endpoint = ep.clone();
            cfg.transfer_destination = Some(TransferDestination {
                endpoint: ep.clone(),
                access_key_id: "dest-key".into(),
                secret_access_key: "dest-secret".into(),
                session_token: None,
                region: "us-east-1".into(),
            });
            cfg.credentials = Credentials::Scoped(Arc::new(provider_cfg));
            cfg.transfer_scratch = Some(TransferScratch {
                endpoint: ep,
                bucket: "versioned-scratch".into(),
                prefix: "d1".into(),
                region: "us-east-1".into(),
            });
        })
        .await;
        let (mut receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        materialize_d1(&artifacts, &mut receipt);
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let (status, error) =
            call_import(&h, &token, &dest, import_body(&endpoint, &receipt)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_scratch_versioned", "{error}");
        assert!(
            provider.minted().is_empty(),
            "no child key is minted for a versioned bucket"
        );
        assert!(
            fleet_keys_in(&artifacts).is_empty(),
            "the destination was never contacted"
        );
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &dest.id)
                .await
                .unwrap(),
            "held"
        );
    }

    #[tokio::test]
    async fn a_failed_d1_verification_never_contacts_the_destination() {
        let (endpoint, artifacts) = spawn_stateful_s3_stub().await;
        let ep = endpoint.clone();
        let provider = TestProvider::default();
        let provider_cfg = provider.clone();
        let h = Harness::with_config(move |cfg| {
            cfg.s3_endpoint = ep.clone();
            cfg.s3_public_endpoint = ep.clone();
            cfg.transfer_destination = Some(TransferDestination {
                endpoint: ep.clone(),
                access_key_id: "dest-key".into(),
                secret_access_key: "dest-secret".into(),
                session_token: None,
                region: "us-east-1".into(),
            });
            cfg.credentials = Credentials::Scoped(Arc::new(provider_cfg));
            cfg.transfer_scratch = Some(TransferScratch {
                endpoint: ep,
                bucket: "scratch".into(),
                prefix: "d1".into(),
                region: "us-east-1".into(),
            });
            // Reach past the artifact copy so a key-mapping error would be
            // distinguishable from the expected deploy failure.
            cfg.cello_bin = "/bin/false".into();
        })
        .await;
        let (mut receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        materialize_d1(&artifacts, &mut receipt);
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let (status, error) =
            call_import(&h, &token, &dest, import_body(&endpoint, &receipt)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{error}");
        assert_ne!(
            error["code"], "transfer_d1_missing_owner",
            "the verified artifact's D1 objects mapped to the wrong scratch keys: {error}"
        );
        assert!(
            fleet_keys_in(&artifacts).is_empty(),
            "the destination was never contacted"
        );
        assert!(h.state.wal.read_manifest("shop").await.unwrap().is_none());
        let operation_id = d1_operation_id(&dest.id, "import-1");
        let minted = provider.minted();
        assert_eq!(minted.len(), 1, "one child key minted");
        assert_eq!(minted[0].0, "scratch", "the dedicated scratch bucket");
        assert_eq!(
            minted[0].1,
            format!("d1/d1-verify/{operation_id}/"),
            "the child key is scoped to exactly this operation prefix"
        );
        assert_eq!(provider.revoked(), vec!["scratch-1".to_string()]);
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM scoped_credential WHERE scope LIKE 'transfer:%'",
        )
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(rows, 0, "the one-operation key row is gone");
    }

    #[tokio::test]
    async fn a_durable_d1_cell_without_a_declaration_is_refused_before_destination_contact() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (mut receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        materialize_d1(&artifacts, &mut receipt);
        rewrite_manifest(&artifacts, &mut receipt, |manifest| {
            manifest["d1"] = json!([]);
        });
        receipt["d1"] = json!([]);
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let (status, error) =
            call_import(&h, &token, &dest, import_body(&endpoint, &receipt)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_undeclared_cell", "{error}");
        assert!(fleet_keys(&h).is_empty());
    }

    #[tokio::test]
    async fn a_failed_scratch_reap_keeps_the_grant_and_a_retry_settles_it() {
        let (endpoint, artifacts) = spawn_stateful_s3_stub().await;
        let ep = endpoint.clone();
        let provider = TestProvider::default();
        let provider_cfg = provider.clone();
        let h = Harness::with_config(move |cfg| {
            cfg.s3_endpoint = ep.clone();
            cfg.s3_public_endpoint = ep.clone();
            cfg.transfer_destination = Some(TransferDestination {
                endpoint: ep.clone(),
                access_key_id: "dest-key".into(),
                secret_access_key: "dest-secret".into(),
                session_token: None,
                region: "us-east-1".into(),
            });
            cfg.credentials = Credentials::Scoped(Arc::new(provider_cfg));
            cfg.transfer_scratch = Some(TransferScratch {
                endpoint: ep,
                bucket: "scratch".into(),
                prefix: "d1".into(),
                region: "us-east-1".into(),
            });
            cfg.cello_bin = "/bin/false".into();
        })
        .await;
        let (mut receipt, dest, _) = export_fixture_on(&h, &endpoint, &artifacts, &artifacts).await;
        materialize_d1(&artifacts, &mut receipt);
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);

        artifacts
            .lock()
            .unwrap()
            .insert("\u{0}fail-delete".into(), "1".into());
        let (status, error) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending", "{error}");
        assert!(
            provider.revoked().is_empty(),
            "the cleanup grant stays live"
        );
        let claim: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'import-1'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(claim.0, "cleanup", "the operation is resumable, not burned");
        assert_eq!(
            provider.minted().len(),
            1,
            "retry does not mint a second cleanup key"
        );
        assert!(fleet_keys_in(&artifacts).is_empty());
        let mut bypass = body.clone();
        bypass["operationKey"] = json!("import-bypass");
        let (status, error) = call_import(&h, &token, &dest, bypass).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending", "{error}");
        assert_eq!(provider.minted().len(), 1, "a new key mints nothing");

        artifacts.lock().unwrap().remove("\u{0}fail-delete");
        let (status, error) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_settled", "{error}");
        assert_eq!(
            claim_status(&h, &dest).await,
            "failed",
            "confirmed cleanup closes the claim; the destination phase is untouched"
        );
        assert_eq!(provider.revoked(), vec!["scratch-1".to_string()]);
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM scoped_credential WHERE scope LIKE 'transfer:%'",
        )
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(rows, 0);
        assert!(fleet_keys_in(&artifacts).is_empty());

        // The scratch-free destination is still `staging`; the exact failed
        // claim is the abandon authority, after which the guarded delete opens.
        assert!(
            crate::service::fence::require_deletable(&h.state.pool, &dest.id)
                .await
                .is_err()
        );
        let path = format!("/api/v1/projects/{}/transfer/import/abandon", dest.id);
        let (status, error) =
            post(&h, &path, Some(&token), json!({"operationKey": "import-1"})).await;
        assert_eq!(status, StatusCode::OK, "{error}");
        let phase: (String,) =
            sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "aborted");
        crate::service::fence::require_deletable(&h.state.pool, &dest.id)
            .await
            .expect("settled abort admits the guarded delete");
    }

    async fn claim_status(h: &Harness, dest: &App) -> String {
        let row: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'import-1'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        row.0
    }

    #[tokio::test]
    async fn refuses_redirected_keys_secret_mismatches_and_d1_alias_confusion() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;

        // A cell key redirected away from its source key.
        let mut redirected = receipt.clone();
        rewrite_manifest(&artifacts, &mut redirected, |manifest| {
            let entry = manifest["objects"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|entry| entry["kind"] == "cell")
                .unwrap();
            entry["key"] = json!(format!("{ARTIFACT_ROOT}/elsewhere/cell"));
        });
        let mut redirected_body = import_body(&endpoint, &redirected);
        redirected_body["operationKey"] = json!("import-redirect");
        let (status, error) = call_import(&h, &token, &dest, redirected_body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert!(
            error["code"] == "transfer_object_mismatch"
                || error["code"] == "transfer_manifest_invalid",
            "{error}"
        );

        // A secret inventory that disagrees with the trusted receipt.
        let mut secrets = receipt.clone();
        rewrite_manifest(&artifacts, &mut secrets, |manifest| {
            manifest["secrets"]["names"] = json!(["API_KEY", "OTHER"]);
        });
        let mut secrets_body = import_body(&endpoint, &secrets);
        secrets_body["operationKey"] = json!("import-secrets");
        reset_quarantine(&h, &dest, "import-secrets").await;
        let (status, error) = call_import(&h, &token, &dest, secrets_body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_manifest_invalid");

        // A D1 declaration whose identity no longer derives its cell.
        let mut d1 = receipt.clone();
        let manifest = rewrite_manifest(&artifacts, &mut d1, |manifest| {
            manifest["d1"][0]["identity"] = json!("evil");
        });
        d1["d1"] = manifest["d1"].clone();
        let mut d1_body = import_body(&endpoint, &d1);
        d1_body["operationKey"] = json!("import-d1");
        reset_quarantine(&h, &dest, "import-d1").await;
        let (status, error) = call_import(&h, &token, &dest, d1_body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_manifest_invalid");
        assert!(fleet_keys(&h).is_empty());
    }

    #[tokio::test]
    async fn refuses_userinfo_and_a_source_overlapping_the_destination() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;

        let mut userinfo = import_body(&endpoint, &receipt);
        userinfo["source"]["endpoint"] = json!("http://user:pass@127.0.0.1:9000");
        let (status, error) = call_import(&h, &token, &dest, userinfo).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        // The response policy rewrites a plain-text 4xx to a stable JSON code.
        assert_eq!(error["code"], "invalid_request", "{error}");

        let mut overlap = import_body(&endpoint, &receipt);
        overlap["source"]["endpoint"] = json!(h.state.config.s3_endpoint);
        overlap["source"]["bucket"] = json!(h.state.config.s3_bucket);
        overlap["source"]["prefix"] = json!("fleets/shop");
        let (status, error) = call_import(&h, &token, &dest, overlap).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["code"], "invalid_request", "{error}");
    }

    #[tokio::test]
    async fn a_failed_import_leaves_the_destination_empty_and_held() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let missing_key = format!("{ARTIFACT_ROOT}/fleets/shop/r2/assets/logo.png");
        let original = stub_object(&artifacts, &missing_key).expect("artifact object");
        artifacts.lock().unwrap().remove(&missing_key);

        let body = import_body(&endpoint, &receipt);
        let (status, error) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_source_object_missing");
        assert!(fleet_keys(&h).is_empty(), "no partial fleet objects");
        assert!(
            h.state.wal.read_manifest("shop").await.unwrap().is_none(),
            "no partial git state"
        );
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &dest.id)
                .await
                .unwrap(),
            "held"
        );
        let claims: i64 =
            sqlx::query_scalar("SELECT count(*) FROM transfer_import WHERE project_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(claims, 0, "a pre-effect failure leaves the key unused");
        let phase: (String,) =
            sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "quarantine");

        // The same key is retryable once the artifact is whole again; the
        // reset proved that no destination effect was launched.
        seed(
            &artifacts,
            &missing_key,
            &original,
            &[("content-type", "application/octet-stream")],
        );
        let (status, imported) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::OK, "{imported}");
        assert_eq!(
            stub_object(&h.s3_objects, "fleets/shop/r2/assets/logo.png").as_deref(),
            Some(R2_BODY)
        );
    }

    #[tokio::test]
    async fn a_stale_running_claim_cannot_clear_unproven_destination_state() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let hash = import_hash(&h, &dest, &body).await;
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'import-1', 'test', ?, 'running', NULL, '2000-01-01T00:00:00.000Z', NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .execute(&h.state.pool)
        .await
        .unwrap();
        stage_embargo(&h, &dest, "import-1", "2000-01-01T00:00:00.000Z").await;
        // A previous run wrote one object and initialized git before dying.
        seed(
            &h.s3_objects,
            "fleets/shop/cells/cell-a/state/99999999.sst",
            "partial",
            &[("content-type", "application/octet-stream")],
        );
        h.state.wal.init_repo("shop").await.unwrap();

        let (status, error) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_resume_unproven", "{error}");
        assert_eq!(
            stub_object(&h.s3_objects, "fleets/shop/cells/cell-a/state/99999999.sst").as_deref(),
            Some("partial"),
            "destructive cleanup is refused before any delete"
        );
        assert!(
            stub_object(&h.s3_objects, "fleets/shop/cells/cell-a/state/00000001.sst").is_none(),
            "the new install never ran"
        );
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &dest.id)
                .await
                .unwrap(),
            "held"
        );
    }

    #[tokio::test]
    async fn a_clean_stale_held_claim_resumes_without_clearing() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let hash = import_hash(&h, &dest, &body).await;
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'import-1', 'test', ?, 'running', NULL, '2000-01-01T00:00:00.000Z', NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .execute(&h.state.pool)
        .await
        .unwrap();
        stage_embargo(&h, &dest, "import-1", "2000-01-01T00:00:00.000Z").await;

        let (status, imported) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::OK, "{imported}");
        assert!(
            !clear_was_called_for(&dest.id),
            "a clean held resume must not blanket-clear the destination"
        );
        assert_eq!(
            stub_object(&h.s3_objects, "fleets/shop/r2/assets/logo.png").as_deref(),
            Some(R2_BODY)
        );
        assert_eq!(claim_status(&h, &dest).await, "completed");
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &dest.id)
                .await
                .unwrap(),
            "held"
        );
    }

    #[tokio::test]
    async fn a_clean_stale_claim_on_an_active_project_is_refused_without_clearing() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let hash = import_hash(&h, &dest, &body).await;
        crate::db::set_project_state(&h.state.pool, &dest.id, "active", "test")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'import-1', 'test', ?, 'running', NULL, '2000-01-01T00:00:00.000Z', NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .execute(&h.state.pool)
        .await
        .unwrap();
        stage_embargo(&h, &dest, "import-1", "2000-01-01T00:00:00.000Z").await;

        let (status, error) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_resume_unproven", "{error}");
        assert!(
            !clear_was_called_for(&dest.id),
            "an unproven stale claim keeps every destination byte"
        );
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &dest.id)
                .await
                .unwrap(),
            "active"
        );
        assert!(fleet_keys(&h).is_empty(), "no destination write ran");
    }

    #[tokio::test]
    async fn a_cleanup_claim_never_touches_a_newer_committed_install() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let (status, newer) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{newer}");
        let newer: ImportReceipt = serde_json::from_value(newer).unwrap();
        // The newer import is committed and activated before the old cleanup
        // operation is retried.
        crate::db::set_project_state(&h.state.pool, &dest.id, "active", "test")
            .await
            .unwrap();
        let before = h.s3_objects.lock().unwrap().clone();
        let hash = import_hash(&h, &dest, &body).await;
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'import-old', 'test', ?, 'cleanup', NULL, '2000-01-01T00:00:00.000Z', NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .execute(&h.state.pool)
        .await
        .unwrap();

        let mut old = body;
        old["operationKey"] = json!("import-old");
        let (status, error) = call_import(&h, &token, &dest, old).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending", "{error}");
        assert_eq!(
            before,
            *h.s3_objects.lock().unwrap(),
            "cleanup performed zero destination PUT/DELETE"
        );
        let stored: (Option<String>,) = sqlx::query_as(
            "SELECT receipt FROM transfer_import WHERE project_id = ? AND operation_key = 'import-1'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        let stored: ImportReceipt = serde_json::from_str(stored.0.as_deref().unwrap()).unwrap();
        assert_eq!(stored, newer, "the newer receipt is unchanged");
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &dest.id)
                .await
                .unwrap(),
            "active",
            "the newer activation is unchanged"
        );
    }

    #[tokio::test]
    async fn refuses_a_live_claim_and_an_idempotency_mismatch() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let hash = import_hash(&h, &dest, &body).await;
        let live_token = crate::models::now_iso();
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'import-live', 'test', ?, 'running', NULL, ?, NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .bind(&live_token)
        .execute(&h.state.pool)
        .await
        .unwrap();
        stage_embargo(&h, &dest, "import-live", &live_token).await;
        let mut live = body.clone();
        live["operationKey"] = json!("import-live");
        let (status, error) = call_import(&h, &token, &dest, live).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_in_progress");

        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'import-mismatch', 'test', 'different-hash', 'completed', NULL, ?, ?)",
        )
        .bind(&dest.id)
        .bind(crate::models::now_iso())
        .bind(crate::models::now_iso())
        .execute(&h.state.pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE project_write_embargo SET phase = 'staged', operation_key = 'import-mismatch' \
             WHERE app_id = ?",
        )
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .unwrap();
        let mut mismatch = body;
        mismatch["operationKey"] = json!("import-mismatch");
        let (status, error) = call_import(&h, &token, &dest, mismatch).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "idempotency_key_mismatch");
    }

    #[tokio::test]
    async fn refuses_a_source_host_that_is_not_allowlisted() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;

        let mut body = import_body(&endpoint, &receipt);
        // A loopback port that is neither configured nor allowlisted. Before
        // the allowlist this reached the claim and failed only after dialing.
        body["source"]["endpoint"] = json!("http://127.0.0.1:1");
        let (status, error) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert!(fleet_keys(&h).is_empty());
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM transfer_import WHERE project_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(rows, 0, "a refused source never claims the destination");
    }

    #[tokio::test]
    async fn refuses_an_allowlisted_hostname_that_resolves_to_loopback() {
        let (endpoint, artifacts) = spawn_stateful_s3_stub().await;
        let ep = endpoint.clone();
        let h = Harness::with_config(move |cfg| {
            cfg.transfer_destination = Some(TransferDestination {
                endpoint: ep,
                access_key_id: "dest-key".into(),
                secret_access_key: "dest-secret".into(),
                session_token: None,
                region: "us-east-1".into(),
            });
            cfg.transfer_source_hosts = vec![TransferSourceHost {
                host: "localhost".into(),
                port: None,
            }];
        })
        .await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let (_, port) = endpoint_host_port(&endpoint).unwrap();

        let mut body = import_body(&endpoint, &receipt);
        body["source"]["endpoint"] = json!(format!("http://localhost:{port}"));
        let (status, error) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["code"], "invalid_request", "{error}");
        assert!(fleet_keys(&h).is_empty());
    }

    #[tokio::test]
    async fn complete_refuses_a_row_that_appeared_after_the_claim() {
        let h = Harness::new().await;
        let app = h.seed_app("shop").await;
        crate::db::set_project_state(&h.state.pool, &app.id, "held", "test")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'import-1', 'test', 'hash', 'running', NULL, 'token-1', NULL)",
        )
        .bind(&app.id)
        .execute(&h.state.pool)
        .await
        .unwrap();
        quarantine(&h, &app, "import-1").await;
        stage_embargo(&h, &app, "import-1", "token-1").await;
        // A domain appeared while the objects were being installed: the
        // completion transaction must refuse instead of overwriting it.
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, status, token, verified_at, created_at) \
             VALUES ('raced.example', ?, 'pending', '', NULL, ?)",
        )
        .bind(&app.id)
        .bind(crate::models::now_iso())
        .execute(&h.state.pool)
        .await
        .unwrap();

        let now = crate::models::now_iso();
        let doc: ProjectDoc = serde_json::from_value(json!({
            "format": crate::service::transfer::PROJECT_FORMAT,
            "exportedAt": now,
            "project": {
                "id": app.id,
                "slug": "shop",
                "name": "shop",
                "subdomain": "shop.localhost",
                "state": "held",
                "lastDeploySha": null,
                "updatedAt": now,
            },
            "limits": {
                "clientRpm": null,
                "appRpm": null,
                "memoryMb": null,
                "cpuMaxPercent": null,
                "pidsMax": null,
                "sleepAfterS": null,
                "indexPolicy": "index",
                "monthlyCap": null,
                "logRetentionDays": null,
                "backupsKeep": null,
                "perClient": false,
                "defaults": {
                    "clientRpm": 0,
                    "appRpm": 0,
                    "memoryMb": 0,
                    "memoryMaxMb": null,
                    "cpuMaxPercent": null,
                    "cpuMaxPercentMax": 100,
                    "pidsMax": 0,
                    "pidsMaxMax": 0,
                    "defaultSleepAfterS": 0,
                },
            },
            "env": [],
            "secrets": {"exported": false, "resetRequired": true, "names": []},
        }))
        .unwrap();
        let receipt: ImportReceipt = serde_json::from_value(json!({
            "operationKey": "import-1",
            "projectId": app.id,
            "sourceProjectId": "source",
            "sourceSlug": "shop",
            "fenceId": "fence-1",
            "manifestSha256": "0".repeat(64),
            "manifestSize": 1,
            "projectSha256": "0".repeat(64),
            "objects": 0,
            "bytes": 0,
            "cells": [],
            "d1": [],
            "git": {"state": "empty"},
            "secretsRequired": [],
            "env": [],
            "state": "held",
            "warnings": [],
        }))
        .unwrap();

        let error = complete(
            &h.state.pool,
            &app.id,
            "import-1",
            "token-1",
            &doc,
            &receipt,
        )
        .await
        .expect_err("a concurrent row must fail completion");
        match error {
            Failure::Conflict { code, message } => {
                assert_eq!(code, "transfer_destination_not_empty");
                assert!(message.contains("domains"), "{message}");
            }
            other => panic!("unexpected failure: {other:?}"),
        }
        let status_row: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'import-1'",
        )
        .bind(&app.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(status_row.0, "running", "nothing committed");
    }

    /// Raw stored bytes, decoding the stateful stub's binary hex marker.
    fn stored_bytes(objects: &Objects, key: &str) -> Vec<u8> {
        let value = stub_object(objects, key).expect("stored object");
        let Some(hex) = value.strip_prefix("\u{0}hex\u{0}") else {
            return value.into_bytes();
        };
        assert!(hex.len().is_multiple_of(2), "hex body");
        let mut bytes = Vec::with_capacity(hex.len() / 2);
        for pair in hex.as_bytes().chunks(2) {
            let hi = (pair[0] as char).to_digit(16).expect("hex");
            let lo = (pair[1] as char).to_digit(16).expect("hex");
            bytes.push(((hi << 4) | lo) as u8);
        }
        bytes
    }

    #[tokio::test]
    async fn imports_a_refs_only_export_without_a_declared_head() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let bundle_key = artifact_manifest(&artifacts)["git"]["key"]
            .as_str()
            .expect("bundle key")
            .to_string();
        let bundle = stored_bytes(&artifacts, &bundle_key);
        let headers = s3_object_headers(&artifacts, &bundle_key).expect("bundle headers");
        let headers: Vec<(String, String)> = headers
            .into_iter()
            .filter(|(name, _)| name != "x-amz-meta-noite-head")
            .collect();
        let refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        seed_s3_object_bytes_with_headers(&artifacts, &bundle_key, &bundle, &refs);

        let mut refs_only = receipt.clone();
        let manifest = rewrite_manifest(&artifacts, &mut refs_only, |manifest| {
            if let Some(git) = manifest["git"].as_object_mut() {
                git.remove("head");
            }
            // The bundle entry's preserved header set must drop the head
            // metadata too: the verifier compares it exactly.
            if let Some(entry) = manifest["objects"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|entry| entry["kind"] == "git")
            {
                if let Some(headers) = entry["headers"].as_object_mut() {
                    headers.remove("x-amz-meta-noite-head");
                }
            }
        });
        refs_only["git"] = manifest["git"].clone();

        let mut body = import_body(&endpoint, &refs_only);
        body["operationKey"] = json!("import-refs-only");
        let (status, imported) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::OK, "{imported}");
        assert!(imported["git"]["head"].is_null(), "{imported}");
        let mirror = h.state.wal.ensure_synced("shop").await.unwrap();
        let refs = git_refs(&mirror).await.unwrap();
        assert!(refs.contains_key("refs/heads/main"), "{refs:?}");
    }

    #[tokio::test]
    async fn an_empty_git_artifact_clears_a_pre_existing_mirror() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        // A local mirror from a deleted/abandoned project with the same slug.
        // The fixture's work dirs are reused per harness; start clean.
        let _ = std::fs::remove_dir_all(h.dir.join("git-work"));
        let _ = std::fs::remove_dir_all(h.dir.join("git-empty"));
        seed_git(&h, &dest).await;
        let bare = crate::host::git_http::http_bare(&h.state.config, &dest.slug);
        assert!(bare.exists());

        let mut no_git = receipt.clone();
        let manifest = rewrite_manifest(&artifacts, &mut no_git, |manifest| {
            manifest["git"] = json!({"state": "empty"});
            manifest["objects"]
                .as_array_mut()
                .unwrap()
                .retain(|entry| entry["kind"] != "git");
            // Counts and totals must still describe the list exactly.
            let objects = manifest["objects"].as_array().unwrap();
            let count = objects.len() as u64;
            let bytes: u64 = objects
                .iter()
                .map(|entry| entry["size"].as_u64().unwrap_or(0))
                .sum();
            manifest["counts"]["objects"] = json!(count);
            manifest["counts"]["bytes"] = json!(bytes);
        });
        no_git["git"] = manifest["git"].clone();
        no_git["objects"] = manifest["counts"]["objects"].clone();
        no_git["bytes"] = manifest["counts"]["bytes"].clone();

        let mut body = import_body(&endpoint, &no_git);
        body["operationKey"] = json!("import-no-git");
        let (status, imported) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::OK, "{imported}");
        assert!(
            !bare.exists(),
            "an empty artifact must not leave a pre-existing git mirror"
        );
    }

    #[tokio::test]
    async fn abandon_requires_the_matching_embargo_operation() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let hash = import_hash(&h, &dest, &body).await;
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'stuck', 'test', ?, 'running', NULL, '2026-01-01T00:00:00.000Z', NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .execute(&h.state.pool)
        .await
        .unwrap();
        stage_embargo(&h, &dest, "another-operation", "2026-01-01T00:00:00.000Z").await;

        let path = format!("/api/v1/projects/{}/transfer/import/abandon", dest.id);
        let (status, error) = post(&h, &path, Some(&token), json!({"operationKey": "stuck"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_destination_embargoed", "{error}");
        let claim: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'stuck'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(claim.0, "running", "the claim stays open");
        assert!(fleet_keys(&h).is_empty(), "no cleanup delete ran");
    }

    #[tokio::test]
    async fn abandon_refuses_an_unsettled_staging_effect_before_any_delete() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let hash = import_hash(&h, &dest, &body).await;
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'stuck', 'test', ?, 'running', NULL, '2026-01-01T00:00:00.000Z', NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .execute(&h.state.pool)
        .await
        .unwrap();
        stage_embargo(&h, &dest, "stuck", "2026-01-01T00:00:00.000Z").await;
        sqlx::query(
            "INSERT INTO project_data_intent (intent_id, app_id, operation, armed_at) \
             VALUES ('intent-1', ?, 'put', 't')",
        )
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .unwrap();

        let path = format!("/api/v1/projects/{}/transfer/import/abandon", dest.id);
        let (status, error) = post(&h, &path, Some(&token), json!({"operationKey": "stuck"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_claim_unsettled", "{error}");
        let claim: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'stuck'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(claim.0, "running", "the claim stays open");
        let phase: (String,) =
            sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "staging", "the embargo did not move");
        assert!(fleet_keys(&h).is_empty(), "no cleanup delete ran");
    }

    #[tokio::test]
    async fn an_operator_can_abandon_a_stuck_claim_before_the_stale_lease() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let hash = import_hash(&h, &dest, &body).await;
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'stuck', 'test', ?, 'running', NULL, '2026-01-01T00:00:00.000Z', NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .execute(&h.state.pool)
        .await
        .unwrap();
        stage_embargo(&h, &dest, "stuck", "2026-01-01T00:00:00.000Z").await;
        // The dead run left one object and initialized the mirror.
        seed(
            &h.s3_objects,
            "fleets/shop/cells/cell-a/state/dead.sst",
            "partial",
            &[("content-type", "application/octet-stream")],
        );
        h.state.wal.init_repo("shop").await.unwrap();

        let path = format!("/api/v1/projects/{}/transfer/import/abandon", dest.id);
        let (status, abandoned) =
            post(&h, &path, Some(&token), json!({"operationKey": "stuck"})).await;
        assert_eq!(status, StatusCode::OK, "{abandoned}");
        assert_eq!(abandoned["status"], "failed");
        let status_row: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'stuck'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(status_row.0, "failed");
        assert!(fleet_keys(&h).is_empty(), "partial fleet objects cleared");
        assert!(
            !crate::host::git_http::http_bare(&h.state.config, "shop").exists(),
            "partial mirror cleared"
        );

        // The abort committed; repeating it is a truthful replay, not an
        // unknown outcome (a lost response must be recoverable).
        let (status, replay) =
            post(&h, &path, Some(&token), json!({"operationKey": "stuck"})).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["status"], "failed");
        let phase: (String,) =
            sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "aborted");
        let intents: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_data_intent WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(intents, 0, "every effect row is settled before aborted");

        let (status, error) = post(
            &h,
            &path,
            Some(&token),
            json!({"operationKey": "no-such-claim"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_destination_embargoed");
    }

    #[tokio::test]
    async fn a_pre_effect_failure_resets_quarantine_and_the_same_key_succeeds() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        // A foreign object under the destination fleet prefix makes the fresh
        // claim fail before any write. Nothing is owned, so the binding must
        // return to quarantine and the same key must remain usable.
        seed(
            &h.s3_objects,
            "fleets/shop/stray",
            "foreign",
            &[("content-type", "application/octet-stream")],
        );
        let (status, error) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_destination_not_empty");
        let phase: (String, Option<String>) =
            sqlx::query_as("SELECT phase, claim_token FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "quarantine", "no effect means no abort trap");
        assert_eq!(phase.1, None);
        let claims: i64 =
            sqlx::query_scalar("SELECT count(*) FROM transfer_import WHERE project_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(claims, 0, "the key is unused");
        let intents: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_data_intent WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(intents, 0);

        h.s3_objects.lock().unwrap().remove("fleets/shop/stray");
        let (status, imported) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{imported}");
        let phase: (String,) =
            sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "staged");
        let intents: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_data_intent WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(intents, 0, "every effect is acknowledged before completion");
        let (status, replay) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay, imported);
    }

    #[tokio::test]
    async fn a_resume_over_an_armed_effect_keeps_bytes_and_blocks_abort_and_delete() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let mut body = import_body(&endpoint, &receipt);
        body["operationKey"] = json!("stuck");
        let hash = import_hash(&h, &dest, &body).await;
        let generation: String =
            sqlx::query_scalar("SELECT generation FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        let stale = "2020-01-01T00:00:00.000Z";
        sqlx::query(
            "UPDATE project_write_embargo SET phase = 'staging', operation_key = 'stuck', \
             claim_token = ? WHERE app_id = ?",
        )
        .bind(stale)
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'stuck', 'test', ?, 'running', NULL, ?, NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .bind(stale)
        .execute(&h.state.pool)
        .await
        .unwrap();
        // A launched PUT whose reply was lost leaves its effect armed.
        crate::db::intent::arm_staging(
            &h.state.pool,
            &dest.id,
            &generation,
            stale,
            "put:fleets/shop/cells/cell-a/state/dead.sst",
            crate::db::intent::Operation::Put,
        )
        .await
        .unwrap();
        seed(
            &h.s3_objects,
            "fleets/shop/cells/cell-a/state/dead.sst",
            "partial",
            &[("content-type", "application/octet-stream")],
        );

        // Reclaim must not adopt or re-key an unknown effect.
        let (status, error) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_resume_unproven");
        let phase: (String,) =
            sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "staging");
        let intents: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_data_intent WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(intents, 1);
        assert!(
            stub_object(&h.s3_objects, "fleets/shop/cells/cell-a/state/dead.sst").is_some(),
            "an ambiguous effect keeps every byte"
        );

        // The abort refuses before any delete; the typed answer says so.
        let path = format!("/api/v1/projects/{}/transfer/import/abandon", dest.id);
        let (status, error) = post(&h, &path, Some(&token), json!({"operationKey": "stuck"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_claim_unsettled");
        assert!(
            stub_object(&h.s3_objects, "fleets/shop/cells/cell-a/state/dead.sst").is_some(),
            "no delete ran"
        );
        assert!(
            crate::service::fence::require_deletable(&h.state.pool, &dest.id)
                .await
                .is_err(),
            "the generic delete stays closed"
        );
    }

    #[tokio::test]
    async fn abandon_never_revokes_a_cleanup_claim_or_its_scratch_obligation() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (_receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let path = format!("/api/v1/projects/{}/transfer/import/abandon", dest.id);
        let key = "stuck";
        let claim = "2020-01-01T00:00:00.000Z";
        sqlx::query(
            "UPDATE project_write_embargo SET phase = 'staging', operation_key = ?, \
             claim_token = ? WHERE app_id = ?",
        )
        .bind(key)
        .bind(claim)
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .unwrap();
        let scope = d1_scratch_scope(&dest.id, &d1_operation_id(&dest.id, key));
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, ?, 'test', 'h', 'cleanup', NULL, ?, NULL)",
        )
        .bind(&dest.id)
        .bind(key)
        .bind(claim)
        .execute(&h.state.pool)
        .await
        .unwrap();

        // A still-owned cleanup claim is the scratch owner's; abandon must
        // not close it.
        let (status, error) = post(&h, &path, Some(&token), json!({"operationKey": key})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending");
        let row: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = ?",
        )
        .bind(&dest.id)
        .bind(key)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(row.0, "cleanup", "the cleanup owner keeps its claim");

        // A crash before status=cleanup can leave the exact scoped
        // credential. That durable obligation also refuses the abort.
        sqlx::query("UPDATE transfer_import SET status = 'running' WHERE project_id = ? AND operation_key = ?")
            .bind(&dest.id)
            .bind(key)
            .execute(&h.state.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO main.scoped_credential \
             (scope, app_id, handle, prefix, store, state, nonce, ciphertext, updated_at) \
             VALUES (?, ?, 'scratch-1', 'scratch/d1-verify/', 'store-1', 'live', ?, ?, 't')",
        )
        .bind(&scope)
        .bind(&dest.id)
        .bind(Vec::<u8>::new())
        .bind(Vec::<u8>::new())
        .execute(&h.state.pool)
        .await
        .unwrap();
        let (status, error) = post(&h, &path, Some(&token), json!({"operationKey": key})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending");
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM main.scoped_credential WHERE scope = ?"
            )
            .bind(&scope)
            .fetch_one(&h.state.pool)
            .await
            .unwrap(),
            1,
            "the scoped credential survives"
        );

        // The transient cleanup lease names the same obligation.
        sqlx::query("DELETE FROM main.scoped_credential WHERE scope = ?")
            .bind(&scope)
            .execute(&h.state.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO transfer_scratch_cleanup (scope, claimed_at) VALUES (?, ?)")
            .bind(&scope)
            .bind(crate::models::now_iso())
            .execute(&h.state.pool)
            .await
            .unwrap();
        let (status, error) = post(&h, &path, Some(&token), json!({"operationKey": key})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending");
        let phase: (String,) =
            sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "staging", "no phase move and no delete");
        assert!(fleet_keys(&h).is_empty());
    }

    #[tokio::test]
    async fn cleanup_refuses_a_drifted_scratch_identity_before_reaping() {
        let (endpoint, artifacts) = spawn_stateful_s3_stub().await;
        let ep = endpoint.clone();
        let provider = TestProvider::default();
        let provider_cfg = provider.clone();
        let h = Harness::with_config(move |cfg| {
            cfg.s3_endpoint = ep.clone();
            cfg.s3_public_endpoint = ep.clone();
            cfg.transfer_destination = Some(TransferDestination {
                endpoint: ep.clone(),
                access_key_id: "dest-key".into(),
                secret_access_key: "dest-secret".into(),
                session_token: None,
                region: "us-east-1".into(),
            });
            cfg.credentials = Credentials::Scoped(Arc::new(provider_cfg));
            cfg.transfer_scratch = Some(TransferScratch {
                endpoint: ep,
                bucket: "scratch".into(),
                prefix: "d1".into(),
                region: "us-east-1".into(),
            });
        })
        .await;
        let (receipt, dest, _) = export_fixture_on(&h, &endpoint, &artifacts, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let mut body = import_body(&endpoint, &receipt);
        body["operationKey"] = json!("stuck");
        let hash = import_hash(&h, &dest, &body).await;
        let stale = "2020-01-01T00:00:00.000Z";
        sqlx::query(
            "UPDATE project_write_embargo SET phase = 'staging', operation_key = 'stuck', \
             claim_token = ? WHERE app_id = ?",
        )
        .bind(stale)
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'stuck', 'test', ?, 'cleanup', NULL, ?, NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .bind(stale)
        .execute(&h.state.pool)
        .await
        .unwrap();
        let operation_id = d1_operation_id(&dest.id, "stuck");
        let scope = d1_scratch_scope(&dest.id, &operation_id);
        let old_prefix = format!("old/d1-verify/{operation_id}/");
        let store = format!(
            "test|{}|scratch",
            h.state
                .config
                .s3_endpoint_as_configured
                .trim_end_matches('/')
        );
        sqlx::query(
            "INSERT INTO main.scoped_credential \
             (scope, app_id, handle, prefix, store, state, nonce, ciphertext, updated_at) \
             VALUES (?, ?, 'scratch-old', ?, ?, 'live', ?, ?, 't')",
        )
        .bind(&scope)
        .bind(&dest.id)
        .bind(&old_prefix)
        .bind(&store)
        .bind(Vec::<u8>::new())
        .bind(Vec::<u8>::new())
        .execute(&h.state.pool)
        .await
        .unwrap();

        // The persisted row names an old prefix. The cleanup must not claim
        // a lease for, reap, or revoke anything derived from today's config.
        let (status, error) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("operation prefix"),
            "{error}"
        );
        assert!(provider.revoked().is_empty());
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM transfer_scratch_cleanup WHERE scope = ?"
            )
            .bind(&scope)
            .fetch_one(&h.state.pool)
            .await
            .unwrap(),
            0,
            "no cleanup lease before identity matches"
        );
        let row: (String, String) =
            sqlx::query_as("SELECT state, prefix FROM main.scoped_credential WHERE scope = ?")
                .bind(&scope)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(row, ("live".to_string(), old_prefix.clone()));

        // The same holds for a prior `revoking` row: it is not silently
        // deleted against the drifted config.
        sqlx::query("UPDATE main.scoped_credential SET state = 'revoking' WHERE scope = ?")
            .bind(&scope)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let (status, error) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending");
        assert!(provider.revoked().is_empty());
        let row: (String, String) =
            sqlx::query_as("SELECT state, prefix FROM main.scoped_credential WHERE scope = ?")
                .bind(&scope)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(row, ("revoking".to_string(), old_prefix));

        // Restoring the prior scratch prefix lets the real same-key retry
        // settle: the exact row is reaped/revoked, the claim closes, and the
        // destination phase is left truthful (staging -> abandon).
        let mut old_state = h.state.clone();
        let mut old_cfg = (*h.state.config).clone();
        old_cfg.transfer_scratch.as_mut().unwrap().prefix = "old".into();
        old_state.config = Arc::new(old_cfg);
        let access = Access {
            grant_id: "test-grant".into(),
            principal_id: "test".into(),
            scopes: vec![Scope::ProjectDeploy],
            resource: Resource::Project {
                project_id: dest.id.clone(),
            },
            expires_at: None,
        };
        let parsed: ImportBody = serde_json::from_value(body.clone()).unwrap();
        let error = import_inner(&old_state, &access, &dest.id, parsed)
            .await
            .expect_err("cleanup still answers a typed 409");
        match &error {
            ApiError::ConflictCode { code, message } => {
                assert_eq!(code, "transfer_d1_cleanup_settled");
                assert!(message.contains("abandon"), "{message}");
            }
            other => panic!("expected cleanup settled: {other:?}"),
        }
        assert_eq!(provider.revoked(), vec!["scratch-old".to_string()]);
        assert!(crate::db::scoped_credential(&h.state.pool, &scope)
            .await
            .unwrap()
            .is_none());
        let claim: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'stuck'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(claim.0, "failed");

        // A legacy/synthetic userinfo endpoint in the *persisted* store is
        // compared raw but never formatted into the tenant-facing refusal.
        let current_prefix = format!("d1/d1-verify/{operation_id}/");
        let leaked_store = "test|http://legacy-user:legacy-secret@rustfs:9000|scratch".to_string();
        sqlx::query(
            "INSERT INTO main.scoped_credential \
             (scope, app_id, handle, prefix, store, state, nonce, ciphertext, updated_at) \
             VALUES (?, ?, 'scratch-leak', ?, ?, 'live', ?, ?, 't')",
        )
        .bind(&scope)
        .bind(&dest.id)
        .bind(&current_prefix)
        .bind(&leaked_store)
        .bind(Vec::<u8>::new())
        .bind(Vec::<u8>::new())
        .execute(&h.state.pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE transfer_import SET status = 'cleanup', finished_at = NULL, started_at = 't2' \
             WHERE project_id = ? AND operation_key = 'stuck'",
        )
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .unwrap();
        let (status, error) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending", "{error}");
        let message = error["message"].as_str().unwrap();
        for secret in ["legacy-user", "legacy-secret", "http://", "rustfs", "test|"] {
            assert!(
                !message.contains(secret),
                "the cleanup refusal leaked {secret:?}: {message}"
            );
        }
        assert!(message.contains("restore the prior NOITE_TRANSFER_SCRATCH_*"));
        assert_eq!(provider.revoked(), vec!["scratch-old".to_string()]);

        // The same holds when the *configured* endpoint carries legacy
        // userinfo: only the generic reason reaches the caller.
        sqlx::query("UPDATE main.scoped_credential SET prefix = ?, store = ? WHERE scope = ?")
            .bind(&current_prefix)
            .bind(&store)
            .bind(&scope)
            .execute(&h.state.pool)
            .await
            .unwrap();
        let mut leak_state = h.state.clone();
        let mut leak_cfg = (*h.state.config).clone();
        leak_cfg.s3_endpoint_as_configured = "http://cfg-user:cfg-secret@rustfs:9000".into();
        leak_state.config = Arc::new(leak_cfg);
        let parsed: ImportBody = serde_json::from_value(body).unwrap();
        let error = import_inner(&leak_state, &access, &dest.id, parsed)
            .await
            .expect_err("configured userinfo drift still refuses");
        match &error {
            ApiError::ConflictCode { code, message } => {
                assert_eq!(code, "transfer_d1_cleanup_pending");
                for secret in ["cfg-user", "cfg-secret", "http://", "rustfs", "test|"] {
                    assert!(
                        !message.contains(secret),
                        "the cleanup refusal leaked {secret:?}: {message}"
                    );
                }
                assert!(message.contains("restore the prior NOITE_TRANSFER_SCRATCH_*"));
            }
            other => panic!("expected a typed cleanup refusal: {other:?}"),
        }
        assert_eq!(provider.revoked(), vec!["scratch-old".to_string()]);
    }

    #[tokio::test]
    async fn a_stale_resume_recovers_existing_scratch_as_cleanup_before_install() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let mut body = import_body(&endpoint, &receipt);
        body["operationKey"] = json!("stuck");
        let hash = import_hash(&h, &dest, &body).await;
        let generation: String =
            sqlx::query_scalar("SELECT generation FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        let stale = "2020-01-01T00:00:00.000Z";
        sqlx::query(
            "UPDATE project_write_embargo SET phase = 'staging', operation_key = 'stuck', \
             claim_token = ? WHERE app_id = ?",
        )
        .bind(stale)
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'stuck', 'test', ?, 'running', NULL, ?, NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .bind(stale)
        .execute(&h.state.pool)
        .await
        .unwrap();
        let scope = d1_scratch_scope(&dest.id, &d1_operation_id(&dest.id, "stuck"));
        sqlx::query(
            "INSERT INTO main.scoped_credential \
             (scope, app_id, handle, prefix, store, state, nonce, ciphertext, updated_at) \
             VALUES (?, ?, 'scratch-1', 'scratch/d1-verify/', 'store-1', 'live', ?, ?, 't')",
        )
        .bind(&scope)
        .bind(&dest.id)
        .bind(Vec::<u8>::new())
        .bind(Vec::<u8>::new())
        .execute(&h.state.pool)
        .await
        .unwrap();
        seed(
            &h.s3_objects,
            "fleets/shop/cells/cell-a/state/dead.sst",
            "partial",
            &[("content-type", "application/octet-stream")],
        );
        assert!(!generation.is_empty());

        // Reclaim must recover the durable scratch as `cleanup` before any
        // destination re-verification or install.
        let (status, error) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending");
        let row: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'stuck'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(row.0, "cleanup");
        let phase: (String,) =
            sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "staging");
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM main.scoped_credential WHERE scope = ?"
            )
            .bind(&scope)
            .fetch_one(&h.state.pool)
            .await
            .unwrap(),
            1
        );
        assert!(stub_object(&h.s3_objects, "fleets/shop/cells/cell-a/state/dead.sst").is_some());

        // The same key reaches the cleanup owner path, and neither the route
        // nor a generic delete may discard the obligation.
        let claim: String = sqlx::query_scalar(
            "SELECT started_at FROM transfer_import WHERE project_id = ? AND operation_key = 'stuck'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        match fail_before_install(&h.state, &dest, "stuck", &claim, &generation)
            .await
            .unwrap()
        {
            Terminal::ScratchOwned => {}
            other => panic!("scratch must block the pre-effect reset: {other:?}"),
        }
        let row: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'stuck'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(row.0, "cleanup");
        let (status, error) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_d1_cleanup_pending");
        match crate::service::fence::require_deletable(&h.state.pool, &dest.id).await {
            Err(ApiError::ConflictCode { code, .. }) => {
                assert_eq!(code, "transfer_d1_cleanup_pending")
            }
            other => panic!("owned scratch must block delete: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_refused_pre_effect_reset_never_clears_the_destination() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (_receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let key = "pre";
        let claim = "2020-01-01T00:00:00.000Z";
        let generation: String =
            sqlx::query_scalar("SELECT generation FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        sqlx::query(
            "UPDATE project_write_embargo SET phase = 'staging', operation_key = ?, \
             claim_token = ? WHERE app_id = ?",
        )
        .bind(key)
        .bind(claim)
        .bind(&dest.id)
        .execute(&h.state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, ?, 'test', 'h', 'running', NULL, ?, NULL)",
        )
        .bind(&dest.id)
        .bind(key)
        .bind(claim)
        .execute(&h.state.pool)
        .await
        .unwrap();
        seed(
            &h.s3_objects,
            "fleets/shop/cells/cell-a/state/dead.sst",
            "partial",
            &[("content-type", "application/octet-stream")],
        );

        // An armed effect refuses the reset; nothing is cleared.
        crate::db::intent::arm_staging(
            &h.state.pool,
            &dest.id,
            &generation,
            claim,
            "put:dead",
            crate::db::intent::Operation::Put,
        )
        .await
        .unwrap();
        match fail_before_install(&h.state, &dest, key, claim, &generation)
            .await
            .unwrap()
        {
            Terminal::Unsettled(1) => {}
            other => panic!("an armed effect must report unsettled: {other:?}"),
        }
        let phase: (String,) =
            sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
                .bind(&dest.id)
                .fetch_one(&h.state.pool)
                .await
                .unwrap();
        assert_eq!(phase.0, "staging");
        assert!(
            stub_object(&h.s3_objects, "fleets/shop/cells/cell-a/state/dead.sst").is_some(),
            "no destructive fallback ran"
        );

        // With the effect gone but the exact claim row missing, the reset
        // still refuses and does not fall back to a clear.
        sqlx::query("DELETE FROM project_data_intent WHERE app_id = ?")
            .bind(&dest.id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM transfer_import WHERE project_id = ? AND operation_key = ?")
            .bind(&dest.id)
            .bind(key)
            .execute(&h.state.pool)
            .await
            .unwrap();
        match fail_before_install(&h.state, &dest, key, claim, &generation)
            .await
            .unwrap()
        {
            Terminal::Unresolved(_) => {}
            other => panic!("an unmatched reset must not clear: {other:?}"),
        }
        assert!(
            stub_object(&h.s3_objects, "fleets/shop/cells/cell-a/state/dead.sst").is_some(),
            "bytes stay"
        );
    }

    #[tokio::test]
    async fn orphaned_import_spools_are_swept_by_age() {
        let dir = crate::testutil::TempDir::new("noite-import-spool");
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = dir.path().to_string_lossy().into_owned();
        let root = dir.path().join(SPOOL_DIR);
        let stale = root.join("import-shop-old");
        let live = root.join("import-shop-new");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(stale.join("0.object"), b"partial").unwrap();
        let file = std::fs::File::open(&stale).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(SystemTime::now() - Duration::from_secs(ORPHAN_SPOOL_SECS + 60)),
        )
        .unwrap();

        assert_eq!(sweep_orphaned_spools(&cfg).await, 1);
        assert!(!stale.exists(), "the stale spool is removed");
        assert!(live.exists(), "a fresh spool is untouched");
    }

    #[test]
    fn spool_capacity_refuses_an_artifact_larger_than_the_volume() {
        let dir = crate::testutil::TempDir::new("noite-import-capacity");
        ensure_spool_capacity(dir.path(), 1).expect("a tiny artifact fits");
        match ensure_spool_capacity(dir.path(), u64::MAX) {
            Err(Failure::Conflict { code, .. }) => {
                assert_eq!(code, "transfer_import_spool_full");
            }
            other => panic!("unexpected result: {other:?}"),
        }
    }
}
