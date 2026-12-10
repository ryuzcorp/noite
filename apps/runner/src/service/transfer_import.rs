//! Operator transfer import (stack spec §7 per-app move).
//!
//! `POST /v2/projects/{id}/transfer/import` installs one project's portable
//! state from an artifact produced by the transfer exporter. It is a
//! project-scoped operation (`project:deploy` on the destination project);
//! the artifact store credentials are supplied explicitly in the request and
//! never default to this runner's own store.
//!
//! The destination contract:
//! - the project already exists, its edge state is `held`, and it is **empty**:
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
//! - on any failure the destination's fleet prefix and git state are cleared,
//!   the claim is closed `failed`, and the project stays `held`. Nothing is
//!   ever activated: the owner activates and re-sets secrets afterwards.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::config::{canonical_transfer_endpoint, Config};
use crate::db;
use crate::host::transfer::{self as storage, Fetched, Keys, Store};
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
/// as the exporter). A live import finishes far inside it.
const STALE_RUNNING_SECS: i64 = 3600;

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
    /// A stale `running` row was reclaimed: the caller owns the token and
    /// must clear the previous run's partial destination state first.
    Resume(String),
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
    let project = project.trim();
    if !access.allows(Scope::ProjectDeploy, Some(project), None) {
        if auditable_own_project(access, project) {
            audit(state, access, project, "denied").await;
        }
        return Err(ApiError::forbidden(
            "grant does not allow deploying to this project",
        ));
    }
    let app = db::get_app(&state.pool, project)
        .await
        .map_err(db_internal)?
        .ok_or_else(|| ApiError::not_found("project not found"))?;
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
    let source = build_source(&state.config, &body.source).map_err(Failure::into_api)?;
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
        limits: ArtifactLimits::default(),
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
                "a previous import for this operationKey failed; use a new operationKey",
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
        Err(ClaimError::Corrupt(detail)) => {
            return Err(ApiError::internal(detail));
        }
        Err(ClaimError::Sql(error)) => {
            return Err(db_internal(error));
        }
    };

    // A fresh claim proved the database empty inside its transaction; the
    // object store is checked separately. A resume owns whatever the previous
    // run left and clears it before installing.
    if resume {
        if let Err(error) = clear_destination(state, &app).await {
            mark_failed(&state.pool, &app.id, &key, &token).await;
            audit(state, access, &app.id, "failed").await;
            tracing::warn!(error = %format!("{error:#}"), "transfer import resume cleanup failed");
            return Err(ApiError::internal_fixed(
                "runner could not clear the previous import's partial state",
            ));
        }
    } else {
        match destination_storage_dirty(state, &app).await {
            Ok(None) => {}
            Ok(Some(reason)) => {
                // Leave the key unused: cleanup of foreign rows/objects is the
                // operator's decision, and the same key may retry afterwards.
                abandon(&state.pool, &app.id, &key, &token).await;
                audit(state, access, &app.id, "denied").await;
                return Err(ApiError::conflict_code(
                    "transfer_destination_not_empty",
                    format!("the destination project is not empty: it has {reason}"),
                ));
            }
            Err(error) => {
                abandon(&state.pool, &app.id, &key, &token).await;
                audit(state, access, &app.id, "failed").await;
                return Err(error.into_api());
            }
        }
    }

    let spool = exec::work_root(&state.config).join(SPOOL_DIR).join(format!(
        "import-{}-{}",
        app.slug,
        crate::models::new_id()
    ));
    if let Err(error) = tokio::fs::create_dir_all(&spool).await {
        mark_failed(&state.pool, &app.id, &key, &token).await;
        audit(state, access, &app.id, "failed").await;
        return Err(api_internal(error));
    }
    let result = install(state, &app, &source, &expected, &key, &token, &spool).await;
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
        Err(error) => {
            let cleanup = clear_destination(state, &app).await;
            mark_failed(&state.pool, &app.id, &key, &token).await;
            audit(state, access, &app.id, "failed").await;
            if let Err(cleanup) = cleanup {
                tracing::warn!(
                    error = %format!("{cleanup:#}"),
                    "transfer import cleanup failed; the destination may hold partial objects"
                );
            }
            Err(error.into_api())
        }
    }
}

/// One install attempt. Every destination write happens here, after the
/// artifact has been fully spooled and verified.
async fn install(
    state: &AppState,
    app: &App,
    source: &ArtifactSource,
    expected: &ExpectedTransfer,
    key: &str,
    token: &str,
    spool_dir: &Path,
) -> Result<ImportReceipt, Failure> {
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

    // Objects: cells (including D1 cell bytes), R2 and both KV blob
    // namespaces. Each PUT is read back and checked for size, SHA-256 and the
    // exact preserved header set.
    for item in &spooled {
        let headers = header_pairs(&item.entry);
        storage::put_file(
            &dest_store,
            &dest_keys,
            &item.key,
            &item.path,
            item.entry.size,
            &headers,
        )
        .await?;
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
        install_git(state, app, &verified.git, path, spool_dir).await?;
    } else if verified.git.state != "empty" {
        return Err(Failure::Conflict {
            code: "transfer_git_mismatch",
            message: "the artifact declares an exported git history without a bundle".into(),
        });
    }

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

    let receipt = build_receipt(app, expected, &verified, key)?;
    complete(
        &state.pool,
        &app.id,
        key,
        token,
        &verified.project,
        &receipt,
    )
    .await?;
    Ok(receipt)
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
async fn install_git(
    state: &AppState,
    app: &App,
    git: &VerifiedGit,
    bundle: &Path,
    spool_dir: &Path,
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
    ryuz_git::import::import_repo(&state.wal, &app.slug, &scratch, &options)
        .await
        .map_err(git_import_failure)?;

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
    let installed_head = head_sha(&mirror).await?;
    if installed_head != git.head {
        return Err(Failure::Conflict {
            code: "transfer_git_mismatch",
            message: "the installed mirror HEAD differs from the manifest".into(),
        });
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

/// Claim `(destination, operationKey)` and prove the destination is held and
/// empty in the same `BEGIN IMMEDIATE` transaction as the insert. A first
/// request sees a dirty destination and inserts nothing; a replay of a
/// completed key returns its receipt; a stale running key is reclaimed.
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
            return Ok(Claim::Mismatch);
        }
        return match status.as_str() {
            "completed" => match receipt {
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
            },
            "running" => {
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
                let token = crate::models::now_iso();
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
            _ => Ok(Claim::Failed),
        };
    }

    // Fresh claim: the destination must be held and empty, checked inside the
    // same write transaction that inserts the claim.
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
    let token = crate::models::now_iso();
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

/// Leave a freshly claimed key unused (a storage precondition failed before
/// any destination write), so the same key may retry after the operator
/// clears the destination.
async fn abandon(pool: &sqlx::SqlitePool, project_id: &str, key: &str, token: &str) {
    let _ = sqlx::query(
        "DELETE FROM transfer_import WHERE project_id = ? AND operation_key = ? \
         AND status = 'running' AND started_at = ?",
    )
    .bind(project_id)
    .bind(key)
    .bind(token)
    .execute(pool)
    .await;
}

/// Close the claim this caller owns. Token-fenced, so an old caller can never
/// close a newer claim after a stale-lease reclaim.
async fn mark_failed(pool: &sqlx::SqlitePool, project_id: &str, key: &str, token: &str) {
    let _ = sqlx::query(
        "UPDATE transfer_import SET status = 'failed', finished_at = ? \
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
    // The destination must still be held, and no tenant env/sealed rows may
    // have appeared while the objects were being installed.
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
    for (reason, sql) in [
        (
            "plaintext env",
            "SELECT 1 FROM app_env WHERE app_id = ? LIMIT 1",
        ),
        (
            "sealed env",
            "SELECT 1 FROM env_secret WHERE owner_kind = 'app' AND owner_id = ? LIMIT 1",
        ),
    ] {
        let found: Option<i64> = sqlx::query_scalar(sql)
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

/// Clear the destination's portable state: its fleet prefix and its git
/// repository (objects, manifest, local mirror). Used before a resumed
/// install and after any failed one; the destination was proven empty or was
/// ours, so this is the same all-or-nothing boundary as the delete path.
async fn clear_destination(state: &AppState, app: &App) -> anyhow::Result<()> {
    let (bucket, fleet_prefix) =
        split_fleet_bucket(&app.fleet_bucket).map_err(|failure| anyhow::anyhow!("{failure}"))?;
    let fleet_prefix = fleet_prefix.trim_matches('/');
    if fleet_prefix.is_empty() {
        anyhow::bail!("the destination fleet bucket names no prefix");
    }
    s3::s3_rm_prefix_verified(&state.config, bucket, &format!("{fleet_prefix}/")).await?;
    state.wal.purge(&app.slug).await?;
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
fn build_source(config: &Config, source: &ImportSource) -> Result<ArtifactSource, Failure> {
    let endpoint = canonical_transfer_endpoint(&source.endpoint).map_err(|detail| {
        Failure::bad(
            "transfer_artifact_source_invalid",
            format!("source endpoint {detail}"),
        )
    })?;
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
        store: Store::new(endpoint, bucket.to_string(), region.to_string()),
        keys: Keys {
            access_key_id: source.access_key_id.clone(),
            secret_access_key: source.secret_access_key.clone(),
            session_token: source.session_token.clone(),
        },
        root,
    })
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

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::api::tests::Harness;
    use crate::config::TransferDestination;
    use crate::models::{AppStatus, EnvSource};
    use crate::testutil::{seed_s3_object_with_headers, spawn_stateful_s3_stub};

    type Objects = Arc<Mutex<BTreeMap<String, String>>>;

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

    async fn seed_source(h: &Harness) -> (App, String) {
        let app = h.seed_app("shop").await;
        let d1_cell = crate::service::transfer::d1_cell_scope("shop-db");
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
            &h.s3_objects,
            "fleets/shop/cells/cell-a/own.json",
            r#"{"node":"node-1","epoch":7}"#,
            &[("content-type", "application/json")],
        );
        seed(
            &h.s3_objects,
            "fleets/shop/cells/cell-a/state/00000001.sst",
            CELL_BODY,
            &octet,
        );
        seed(
            &h.s3_objects,
            &format!("fleets/shop/cells/{d1_cell}/own.json"),
            r#"{"node":"node-2","epoch":3}"#,
            &[("content-type", "application/json")],
        );
        seed(
            &h.s3_objects,
            &format!("fleets/shop/cells/{d1_cell}/state/00000002.sst"),
            D1_BODY,
            &octet,
        );
        seed(
            &h.s3_objects,
            "fleets/shop/r2/assets/logo.png",
            R2_BODY,
            &octet,
        );
        seed(&h.s3_objects, "fleets/shop/kv/blobs/ab12", KV_BODY, &octet);
        seed(
            &h.s3_objects,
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
        let (source, sha) = seed_source(h).await;
        let instance = grant(h, &["instance:state"], "instance", None).await;
        let body = json!({
            "operationKey": "export-1",
            "fenceId": "fence-1",
            "destination": {"endpoint": endpoint, "bucket": "artifact", "prefix": ARTIFACT_ROOT}
        });
        let (status, receipt) = post(
            h,
            &format!("/v2/projects/{}/transfer/export", source.id),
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

    fn import_hash(h: &Harness, dest: &App, body: &Value) -> String {
        let body: ImportBody = serde_json::from_value(body.clone()).unwrap();
        let source = build_source(&h.state.config, &body.source).unwrap();
        body_hash(&dest.id, &source, &body.receipt)
    }

    async fn call_import(h: &Harness, token: &str, dest: &App, body: Value) -> (StatusCode, Value) {
        post(
            h,
            &format!("/v2/projects/{}/transfer/import", dest.id),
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

    fn fleet_keys(h: &Harness) -> Vec<String> {
        let map = h.s3_objects.lock().unwrap();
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
        assert_eq!(inst("r2/assets/logo.png").as_deref(), Some(R2_BODY));
        assert_eq!(inst("kv/blobs/ab12").as_deref(), Some(KV_BODY));
        assert_eq!(inst("kv/blobs-v2/e7/ab12").as_deref(), Some(KV_V2_BODY));
        assert_eq!(
            inst(&format!("cells/{d1_cell}/state/00000002.sst")).as_deref(),
            Some(D1_BODY)
        );
        // Blank owner records at the source epoch: the destination claims its
        // own node, and the source owner record never round-trips.
        let owner: Value = serde_json::from_str(&inst("cells/cell-a/own.json").unwrap()).unwrap();
        assert_eq!(owner, json!({"node": "", "epoch": 7}));
        let d1_owner: Value =
            serde_json::from_str(&inst(&format!("cells/{d1_cell}/own.json")).unwrap()).unwrap();
        assert_eq!(d1_owner, json!({"node": "", "epoch": 3}));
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

        // Still held, never activated, and no serving/route state was added.
        assert_eq!(
            crate::db::get_project_state(&h.state.pool, &dest.id)
                .await
                .unwrap(),
            "held"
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
        crate::db::set_env(&h.state.pool, &dest.id, "EXISTING", "1")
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
        let (status, error) = call_import(&h, &token, &dest, tampered).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_object_mismatch");
        assert!(fleet_keys(&h).is_empty());
        assert!(h.state.wal.read_manifest("shop").await.unwrap().is_none());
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
        let status_row: (String,) = sqlx::query_as(
            "SELECT status FROM transfer_import WHERE project_id = ? AND operation_key = 'import-1'",
        )
        .bind(&dest.id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
        assert_eq!(status_row.0, "failed");

        // The failed key is closed; a new key succeeds once the artifact is
        // whole again, and nothing from the failed attempt survives.
        let (status, error) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "transfer_import_failed");
        seed(
            &artifacts,
            &missing_key,
            &original,
            &[("content-type", "application/octet-stream")],
        );
        let mut retry = import_body(&endpoint, &receipt);
        retry["operationKey"] = json!("import-2");
        let (status, imported) = call_import(&h, &token, &dest, retry).await;
        assert_eq!(status, StatusCode::OK, "{imported}");
        assert_eq!(
            stub_object(&h.s3_objects, "fleets/shop/r2/assets/logo.png").as_deref(),
            Some(R2_BODY)
        );
    }

    #[tokio::test]
    async fn a_stale_running_claim_clears_partial_state_and_resumes() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let hash = import_hash(&h, &dest, &body);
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
        // A previous run wrote one object and initialized git before dying.
        seed(
            &h.s3_objects,
            "fleets/shop/cells/cell-a/state/99999999.sst",
            "partial",
            &[("content-type", "application/octet-stream")],
        );
        h.state.wal.init_repo("shop").await.unwrap();

        let (status, imported) = call_import(&h, &token, &dest, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{imported}");
        assert!(
            stub_object(&h.s3_objects, "fleets/shop/cells/cell-a/state/99999999.sst").is_none(),
            "the stale partial object was cleared"
        );
        assert_eq!(
            stub_object(&h.s3_objects, "fleets/shop/cells/cell-a/state/00000001.sst").as_deref(),
            Some(CELL_BODY)
        );
        let (status, replay) = call_import(&h, &token, &dest, body).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay, imported);
    }

    #[tokio::test]
    async fn refuses_a_live_claim_and_an_idempotency_mismatch() {
        let (h, endpoint, artifacts) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let body = import_body(&endpoint, &receipt);
        let hash = import_hash(&h, &dest, &body);
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, 'import-live', 'test', ?, 'running', NULL, ?, NULL)",
        )
        .bind(&dest.id)
        .bind(&hash)
        .bind(crate::models::now_iso())
        .execute(&h.state.pool)
        .await
        .unwrap();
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
        let mut mismatch = body;
        mismatch["operationKey"] = json!("import-mismatch");
        let (status, error) = call_import(&h, &token, &dest, mismatch).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["code"], "idempotency_key_mismatch");
    }
}
