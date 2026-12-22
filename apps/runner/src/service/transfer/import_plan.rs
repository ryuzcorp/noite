//! Transfer import planning: artifact source parsing plus the install plan.
//!
//! This module decides *what* would be installed and proves it can be:
//! source endpoints, the object plan, receipt validation and the D1
//! verification set. [`super::import_apply`] performs the install,
//! [`super::import_resume`] owns abort and resumability.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::api_error::ApiError;
use crate::config::{
    canonical_transfer_endpoint, endpoint_host_port, transfer_source_host_allowed,
    transfer_source_is_configured, Config,
};
use crate::host::exec;
use crate::models::App;
use crate::service::env::name_valid;
use crate::service::limits;
use crate::transfer::transfer::{self as storage, Keys, Store};
use crate::transfer::transfer_d1::{
    self, ArtifactGrant, D1CellState, D1Inventory, D1VerificationSet, D1VerifyError, DeclaredD1,
    ScratchGrant, ScratchRuntime, VerifiedObject,
};
use crate::AppState;

use super::export::CellView;
use super::import::{db_internal, Failure, ImportReceipt, ImportSource, SPOOL_HEADROOM_BYTES};
use super::import_resume::split_fleet_bucket;
use super::{normalize_prefix, MAX_OBJECT_KEY_BYTES};
use crate::service::transfer::artifact::{ArtifactSource, ExpectedTransfer, VerifiedTransfer};

/// Everything the destination must be empty of before a fresh import. The
/// labels/limits rows are metadata the import overwrites and are deliberately
/// not here; these are the rows a deployed or used project would carry.
pub(crate) const EMPTY_SQL: &[(&str, &str)] = &[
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
        "Storage usage",
        "SELECT 1 FROM storage_usage WHERE app_id = ? LIMIT 1",
    ),
    (
        "Storage usage attempts",
        "SELECT 1 FROM storage_usage_attempt WHERE app_id = ? LIMIT 1",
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

/// Stable, path-safe D1 scratch operation id from the destination project
/// and the import's operation key. The exporter's key is arbitrary bytes and
/// is never used as a path; the hash is domain-separated so two different
/// (project, key) pairs cannot collide by concatenation.
pub(crate) fn d1_operation_id(project_id: &str, operation_key: &str) -> String {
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
pub(crate) async fn scratch_obligation_owned(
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
pub(crate) fn d1_scratch_scope(project_id: &str, operation_id: &str) -> String {
    format!("transfer:{project_id}:{operation_id}")
}

/// The exact prefix the child key may reach: the configured base plus the
/// verifier's derived operation directory. The trailing slash is required by
/// the provider's prefix policy.
pub(crate) fn d1_scratch_prefix(config: &Config, operation_id: &str) -> Option<String> {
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
pub(crate) async fn verify_d1_for_import(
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

    let minted = crate::credentials::transfer_scratch_credentials(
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
            crate::credentials::release_transfer_scratch(&state.pool, &state.config, &scope).await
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
pub(crate) async fn reap_cancelled_d1(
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
            if let Err(error) = crate::credentials::transfer_scratch_identity(&state.config, &row) {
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
    let Ok(minted) = crate::credentials::transfer_scratch_credentials(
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
            crate::credentials::release_transfer_scratch(&state.pool, &state.config, &scope).await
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

pub(crate) struct Planned {
    pub(crate) entry: crate::service::transfer::export::ObjectEntry,
    pub(crate) key: String,
}

pub(crate) struct Spooled {
    pub(crate) entry: crate::service::transfer::export::ObjectEntry,
    pub(crate) key: String,
    pub(crate) path: PathBuf,
}

/// Map every artifact object to its destination key. Cell/owner, R2 and both
/// KV blob families are the verifier's classified view of the manifest; each
/// entry keeps its fleet-relative source key. The project document becomes
/// database rows and the git bundle installs into the destination's node
/// repo, so neither is an S3
/// install key.
pub(crate) fn plan_objects(
    verified: &VerifiedTransfer,
    dest_prefix: &str,
) -> Result<Vec<Planned>, Failure> {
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
    entry: &crate::service::transfer::export::ObjectEntry,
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

pub(crate) fn header_pairs(
    entry: &crate::service::transfer::export::ObjectEntry,
) -> Vec<(String, String)> {
    entry
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

pub(crate) async fn recheck_spool(
    entry: &crate::service::transfer::export::ObjectEntry,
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
pub(crate) async fn validate_installable(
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

pub(crate) fn build_receipt(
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

/// Build the artifact reader from the explicit grant. The endpoint is
/// canonicalized (no userinfo/path/query/fragment), the prefix normalized,
/// and a partial credential is refused before any network call.
pub(crate) async fn build_source(
    config: &Config,
    source: &ImportSource,
) -> Result<ArtifactSource, Failure> {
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
pub(crate) fn ensure_spool_capacity(root: &Path, bytes: u64) -> Result<(), Failure> {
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

/// Reading the artifact from this runner's own store at an overlapping prefix
/// would consume live data instead of an immutable artifact, and the importer
/// would be reading its own writes. Refuse the overlap explicitly; a distinct
/// prefix in the same bucket is a legitimate on-box migration artifact.
pub(crate) fn source_overlaps_destination(
    config: &Config,
    app: &App,
    source: &ArtifactSource,
) -> bool {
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::service::transfer::import::test_support::*;

    use axum::http::StatusCode;
    use serde_json::json;

    use crate::api::tests::Harness;
    use crate::config::{TransferDestination, TransferScratch, TransferSourceHost};
    use crate::credentials::Credentials;
    use crate::testutil::spawn_stateful_s3_stub;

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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
    #[tokio::test]
    async fn refuses_redirected_keys_secret_mismatches_and_d1_alias_confusion() {
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
    async fn refuses_a_source_host_that_is_not_allowlisted() {
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
