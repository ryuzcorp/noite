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

use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use super::artifact::{ArtifactError, ArtifactSource};
use super::export::{CellView, D1View, ExportReceipt, GitView};
use super::idem_key;
use super::import_apply::{import_inner, settle_attempt};
use super::import_plan::scratch_obligation_owned;
use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::config::Config;
use crate::host::exec;
use crate::models::App;
use crate::service::project_lock;
use crate::transfer::transfer::{self as storage};
use crate::AppState;

/// Hard cap on one import request body. The receipt mirrors its manifest's
/// cells/D1/git/secrets and a large project can carry many cells; the
/// artifact itself is never in the body.
pub const MAX_IMPORT_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Spool root under the runner's work volume, like the exporter's: a D1 cell
/// set can be large and the container's `/tmp` is a small tmpfs.
pub(crate) const SPOOL_DIR: &str = "transfer";

/// A stale `running` row may be reclaimed after this lease (the same horizon
/// as the exporter). A live import finishes far inside it: the configured
/// deadline is capped at 3300 s.
pub(crate) const STALE_RUNNING_SECS: i64 = 3600;

/// An import spool directory older than this has no live owner: the import
/// deadline is capped below the stale-claim lease, and the mtime advances
/// with every spool file. The sweep runs on boot and before each import, so
/// a killed runner never accumulates `transfer/import-*` directories.
const ORPHAN_SPOOL_SECS: u64 = STALE_RUNNING_SECS as u64 + 300;

/// Extra free space the spool check keeps beyond the receipt's declared
/// artifact bytes (the manifest, project document, git scratch and filesystem
/// slack are not all counted in that total).
pub(crate) const SPOOL_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;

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

/// The result of claiming (destination, operationKey).
pub(crate) enum Claim {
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
pub(crate) enum ClaimError {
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
pub(crate) enum Failure {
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
    pub(crate) fn bad(code: &'static str, message: impl Into<String>) -> Self {
        Self::Bad {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn into_api(self) -> ApiError {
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

/// How one terminal path ended.
#[derive(Debug)]
pub(crate) enum Terminal {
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

pub(crate) fn unsettled_error(count: i64) -> ApiError {
    ApiError::conflict_code(
        "transfer_claim_unsettled",
        format!(
            "{count} staging effect(s) still have an unknown outcome; no reclaim, abort or delete is authorized and a lost acknowledgement is never treated as settled"
        ),
    )
}

pub(crate) fn scratch_pending_error() -> ApiError {
    ApiError::conflict_code(
        "transfer_d1_cleanup_pending",
        "a detached D1 scratch obligation is still owned; retry the same operationKey's /transfer/import cleanup; it cannot be reset, abandoned or deleted",
    )
}

pub(crate) fn unresolved_error(reason: &str) -> ApiError {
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
pub(crate) async fn arm_effect(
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
pub(crate) async fn arm_cleanup_effect(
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
pub(crate) async fn clear_effect(
    state: &AppState,
    intent: &crate::db::intent::Intent,
) -> Result<(), Failure> {
    crate::db::intent::clear(&state.pool, intent)
        .await
        .map_err(|error| {
            Failure::Internal(anyhow::anyhow!(
                "the acknowledged staging effect could not be settled: {error}"
            ))
        })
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
        match crate::service::projects::resolve_project(&state.pool, trimmed).await {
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
pub(crate) fn body_hash(
    project_id: &str,
    source: &ArtifactSource,
    receipt: &ExportReceipt,
) -> String {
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

pub(crate) fn auditable_own_project(access: &Access, project: &str) -> bool {
    match &access.resource {
        authority::Resource::Instance => true,
        authority::Resource::Project { project_id } => project_id == project,
        authority::Resource::Target { project_id, .. } => project_id == project,
    }
}

pub(crate) async fn audit(state: &AppState, access: &Access, project_id: &str, outcome: &str) {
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

pub(crate) fn db_internal(error: sqlx::Error) -> ApiError {
    tracing::warn!(error = %format!("{error:#}"), "transfer import datastore read failed");
    ApiError::internal("runner could not read the import state")
}

pub(crate) fn api_internal(error: std::io::Error) -> ApiError {
    tracing::warn!(error = %format!("{error:#}"), "transfer import spool failed");
    ApiError::internal("runner could not create the transfer spool")
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use futures::future::BoxFuture;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use std::path::Path;

    use super::*;
    use crate::api::tests::Harness;
    use crate::config::TransferDestination;
    use crate::credentials::{CredentialProvider, MintedKey};
    use crate::models::{AppLimit, EnvSource, ProjectEdge};
    use crate::source::client::ArtifactsHost;
    use crate::testutil::{seed_s3_object_with_headers, spawn_stateful_s3_stub};
    use crate::transfer::fakenode::FakeNode;

    pub(crate) type Objects = Arc<Mutex<BTreeMap<String, String>>>;

    #[derive(Default)]
    pub(crate) struct TestProviderState {
        minted: Vec<(String, String)>,
        revoked: Vec<String>,
        next: u64,
    }

    #[derive(Clone, Default)]
    pub(crate) struct TestProvider {
        state: Arc<Mutex<TestProviderState>>,
    }

    impl TestProvider {
        pub(crate) fn minted(&self) -> Vec<(String, String)> {
            self.state.lock().unwrap().minted.clone()
        }

        pub(crate) fn revoked(&self) -> Vec<String> {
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

    pub(crate) const ARTIFACT_ROOT: &str = "exports/shop";
    pub(crate) const CELL_BODY: &str = "ltx-one";
    pub(crate) const D1_BODY: &str = "d1-ltx";
    pub(crate) const R2_BODY: &str = "png-bytes";
    pub(crate) const KV_BODY: &str = "kv-one";
    pub(crate) const KV_V2_BODY: &str = "kv-two";

    pub(crate) async fn grant(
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

    pub(crate) async fn post(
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

    pub(crate) async fn artifact_harness() -> (Harness, String, Objects, FakeNode) {
        let node = FakeNode::spawn().await;
        let port = node.port();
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
            // The source plane runs against the hermetic fake node: control
            // reads hit its JSON routes, object fetches/pushes its
            // smart-HTTP (real `git http-backend`).
            cfg.source_listen_port = port;
            cfg.source_internal_port = port;
        })
        .await;
        (h, endpoint, objects, node)
    }

    /// Hermetic platform-node client for the fixture's fake (auth is
    /// presence-checked, so any non-empty token dials).
    pub(crate) fn fake_host(h: &Harness) -> ArtifactsHost {
        ArtifactsHost::new(
            &format!("http://127.0.0.1:{}", h.state.config.source_internal_port),
            "fixture-token",
        )
    }

    /// Smart-HTTP remote of one project repo on the fixture's fake node.
    pub(crate) fn fake_remote(h: &Harness, app: &App) -> String {
        ArtifactsHost::git_remote(
            &format!("http://127.0.0.1:{}", h.state.config.source_listen_port),
            "noite",
            &crate::source::identity::repo_name(&app.id),
        )
    }

    pub(crate) fn seed(objects: &Objects, key: &str, body: &str, headers: &[(&str, &str)]) {
        seed_s3_object_with_headers(objects, key, body, headers);
    }

    pub(crate) fn stub_object(objects: &Objects, key: &str) -> Option<String> {
        objects.lock().unwrap().get(key).cloned()
    }

    /// Blocking git subprocesses must never run on a runtime worker: the
    /// stub S3 and fake node live on this test's runtime, and a blocked
    /// worker stalls their bucket reads mid-push (rewrite lookup times out,
    /// the push 401s). Every subprocess goes through the blocking pool.
    pub(crate) async fn git(h: &Harness, cwd: &Path, args: &[&str]) -> String {
        let _ = h;
        let cwd = cwd.to_path_buf();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        tokio::task::spawn_blocking(move || {
            let output = std::process::Command::new("git")
                .args(&args)
                .current_dir(&cwd)
                .env("GIT_AUTHOR_NAME", "Noite")
                .env("GIT_AUTHOR_EMAIL", "noite@example.invalid")
                .env("GIT_COMMITTER_NAME", "Noite")
                .env("GIT_COMMITTER_EMAIL", "noite@example.invalid")
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        })
        .await
        .expect("git task")
    }

    /// Seed one commit on `refs/heads/main` of the project's fake-node repo
    /// through the real smart-HTTP push path (create + Bearer push with the
    /// admin policy). Returns the pushed sha.
    pub(crate) async fn seed_git(h: &Harness, app: &App) -> String {
        let host = fake_host(h);
        let name = crate::source::identity::repo_name(&app.id);
        host.create_repo("noite", &name, "main").await.unwrap();
        // One worktree per app: the same harness seeds several apps in a
        // row, and a reused dir would leave the second commit empty.
        let work = h.dir.join(format!("git-work-{}", app.id));
        std::fs::create_dir_all(&work).unwrap();
        git(h, &work, &["init", "-q", "--initial-branch=main", "."]).await;
        std::fs::write(work.join("a.txt"), "a\n").unwrap();
        git(h, &work, &["add", "-A"]).await;
        git(h, &work, &["commit", "-qm", "init"]).await;
        let sha = git(h, &work, &["rev-parse", "HEAD"]).await;
        // Push through the fake's smart-HTTP like a real client: Bearer
        // auth plus the admin push policy, recorded by the fake. Blocking
        // like any other git subprocess (see [`git`]).
        let remote = fake_remote(h, app);
        let work_push = work.clone();
        let out = tokio::task::spawn_blocking(move || {
            std::process::Command::new("git")
                .args([
                    "-c",
                    "http.extraHeader=Authorization: Bearer fixture-token",
                    "-c",
                    "http.extraHeader=X-Artifacts-Push-Policy: any",
                    "push",
                    "--quiet",
                    &remote,
                    "+refs/heads/main:refs/heads/main",
                ])
                .current_dir(&work_push)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .expect("seed push")
        })
        .await
        .expect("push task");
        assert!(
            out.status.success(),
            "seed push: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        sha
    }

    pub(crate) async fn stage_embargo(
        h: &Harness,
        dest: &App,
        operation_key: &str,
        claim_token: &str,
    ) {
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

    pub(crate) async fn reset_quarantine(h: &Harness, dest: &App, operation_key: &str) {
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

    pub(crate) async fn quarantine(h: &Harness, dest: &App, operation_key: &str) {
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

    pub(crate) async fn certified_fence(h: &Harness, app: &App, fence_id: &str) {
        let begun = crate::db::fence::begin(&h.state.pool, &app.id, fence_id, fence_id, "svc")
            .await
            .expect("begin fence");
        let _ = begun;
        crate::db::fence::mark_quiesced(&h.state.pool, &app.id, fence_id, "test certified")
            .await
            .unwrap()
            .expect("certified transition");
    }

    pub(crate) async fn seed_source_on(h: &Harness, objects: &Objects) -> (App, String) {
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

    pub(crate) async fn export_fixture(
        h: &Harness,
        endpoint: &str,
        objects: &Objects,
    ) -> (Value, App, String) {
        export_fixture_on(h, endpoint, objects, &h.s3_objects).await
    }

    pub(crate) async fn export_fixture_on(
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

    pub(crate) fn import_body(endpoint: &str, receipt: &Value) -> Value {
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

    pub(crate) async fn import_hash(h: &Harness, dest: &App, body: &Value) -> String {
        let body: ImportBody = serde_json::from_value(body.clone()).unwrap();
        let source = build_source(&h.state.config, &body.source).await.unwrap();
        body_hash(&dest.id, &source, &body.receipt)
    }

    pub(crate) async fn call_import(
        h: &Harness,
        token: &str,
        dest: &App,
        body: Value,
    ) -> (StatusCode, Value) {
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

    pub(crate) fn artifact_manifest(objects: &Objects) -> Value {
        let key = format!("{ARTIFACT_ROOT}/manifest.json");
        serde_json::from_str(&stub_object(objects, &key).expect("manifest")).unwrap()
    }

    /// Rewrite the artifact manifest and reseal the receipt's manifest
    /// metadata, so a test can exercise a verifier guard that the exporter
    /// itself never violates.
    pub(crate) fn rewrite_manifest(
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
    pub(crate) fn materialize_d1(artifacts: &Objects, receipt: &mut Value) -> String {
        let cell = crate::service::transfer::export::d1_cell_scope("shop-db");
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

    pub(crate) fn fleet_keys(h: &Harness) -> Vec<String> {
        fleet_keys_in(&h.s3_objects)
    }

    pub(crate) fn fleet_keys_in(objects: &Objects) -> Vec<String> {
        let map = objects.lock().unwrap();
        let mut keys: Vec<String> = map
            .keys()
            .filter(|key| key.starts_with("fleets/shop/"))
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    pub(crate) async fn claim_status(h: &Harness, dest: &App) -> String {
        let row: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'import-1'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        row.0
    }

    /// Raw stored bytes, decoding the stateful stub's binary hex marker.
    pub(crate) fn stored_bytes(objects: &Objects, key: &str) -> Vec<u8> {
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

    use crate::service::transfer::import_plan::build_source;
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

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
}
