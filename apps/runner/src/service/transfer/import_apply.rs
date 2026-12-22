//! Transfer import application: the install itself.
//!
//! [`super::import_plan`] proves the artifact installable; this module runs
//! the single install attempt (spool, object writes, git, D1, receipt) and
//! the pre-install failure paths. [`super::import_resume`] owns abort and
//! resumability.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::db;
use crate::host::exec;
use crate::models::App;
use crate::service::project_lock;
use crate::transfer::transfer::{self as storage, Fetched, Keys, Store};
use crate::AppState;

use super::export::ProjectDoc;
use super::idem_key;
use super::import::{
    api_internal, arm_effect, audit, auditable_own_project, body_hash, clear_effect, db_internal,
    scratch_pending_error, sweep_orphaned_spools, unresolved_error, unsettled_error, Claim,
    ClaimError, Failure, ImportBody, ImportReceipt, Terminal, SPOOL_DIR,
};
use super::import_plan::{
    build_receipt, build_source, ensure_spool_capacity, header_pairs, plan_objects,
    reap_cancelled_d1, recheck_spool, scratch_obligation_owned, source_overlaps_destination,
    validate_installable, verify_d1_for_import, Spooled,
};
use super::import_resume::{
    claim, clear_destination, complete, destination_storage_dirty, mark_cleanup,
    settle_cleanup_claim, split_fleet_bucket,
};
use crate::service::transfer::artifact::{
    spool_verified_object, verify_transfer_artifact, ArtifactLimits, ArtifactSource,
    ExpectedTransfer, VerifiedGit,
};

pub(crate) async fn import_inner(
    state: &AppState,
    access: &Access,
    project: &str,
    body: ImportBody,
) -> Result<ImportReceipt, ApiError> {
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
pub(crate) async fn fail_before_install(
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
pub(crate) async fn settle_attempt(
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
        // above, so any source repo for this project id is an orphan from a
        // deleted or failed project; clear it instead of leaving git state
        // the source never had (plus the legacy local mirror, if one
        // lingers). The purge is one acknowledged effect.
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
        crate::source::platform::delete_repo(&state.pool, &state.config, &app.id)
            .await
            .map_err(Failure::Internal)?;
        let mirror = crate::git::git_http::http_bare(&state.config, &app.slug);
        if mirror.exists() {
            tokio::fs::remove_dir_all(&mirror)
                .await
                .map_err(|error| Failure::Internal(error.into()))?;
        }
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

/// Install the verified git bundle into the destination project's repo on the
/// platform node. The bundle is already spooled and digest-checked; this
/// proves its ref set matches the manifest (and the manifest HEAD resolves
/// inside it), streams it into an empty repo with `import-bundle`, then
/// fetches every node ref back and compares again. A repo that already holds
/// exactly the manifest refs converges the retry instead of failing it.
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
    use crate::source::{identity, platform};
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
    if let Some(head) = &git.head {
        if head_ref(expected_refs, head).is_none() {
            return Err(Failure::Conflict {
                code: "transfer_git_head_unresolved",
                message: "the manifest's git HEAD is not the tip of any ref in the bundle".into(),
            });
        }
    }

    let token = platform::platform_operator_token(&state.pool, &state.config)
        .await
        .map_err(|e| Failure::Internal(anyhow::anyhow!("source token unavailable: {e:#}")))?;
    let host =
        crate::source::client::ArtifactsHost::new(&platform::internal_base(&state.config), &token);
    let name = identity::repo_name(&app.id);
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
    // Create-then-fill: a retried create after a crash converges (an empty
    // repo fills, a repo that already holds exactly this artifact's refs
    // reads as installed), while any other history refuses instead of
    // mixing with the artifact.
    match host.create_repo(identity::NAMESPACE, &name, "main").await {
        Ok(_) => {}
        Err(e) if e.is_conflict() => {}
        Err(e) => {
            return Err(Failure::Internal(anyhow::anyhow!(
                "destination source repo create failed: {e}"
            )));
        }
    }
    let bytes = tokio::fs::read(bundle)
        .await
        .map_err(|error| Failure::Internal(error.into()))?;
    match host.import_bundle(identity::NAMESPACE, &name, bytes).await {
        Ok(_) => {}
        Err(e) if e.is_conflict() => {
            if node_refs_filtered(state, &token, &app.id, spool_dir).await? != *expected_refs {
                return Err(Failure::Conflict {
                    code: "transfer_git_mismatch",
                    message: "the destination source repo already holds different history".into(),
                });
            }
        }
        Err(e) => {
            return Err(Failure::Internal(anyhow::anyhow!(
                "destination source bundle import failed: {e}"
            )));
        }
    }
    clear_effect(state, &intent).await?;

    // Prove what the node serves: fetch every ref back and compare against
    // the manifest (hidden operational refs are filtered on both sides), then
    // compare the declared HEAD only when the manifest declared one — a
    // refs-only export must not reject a valid install.
    let installed = node_refs_filtered(state, &token, &app.id, spool_dir).await?;
    if installed != *expected_refs {
        return Err(Failure::Conflict {
            code: "transfer_git_mismatch",
            message: "the installed source refs differ from the manifest".into(),
        });
    }
    if let Some(head) = &git.head {
        if head_ref(&installed, head).is_none() {
            return Err(Failure::Conflict {
                code: "transfer_git_head_unresolved",
                message: "the manifest's git HEAD is not the tip of any installed ref".into(),
            });
        }
    }
    Ok(())
}

/// Every source ref the platform node serves for one project, minus hidden
/// operational refs (per-build pins coexist with an import). Fetched into a
/// scratch bare repo so arbitrarily large ref sets compare exactly, with no
/// control-API pagination to bound.
async fn node_refs_filtered(
    state: &AppState,
    token: &str,
    app_id: &str,
    spool_dir: &Path,
) -> Result<BTreeMap<String, String>, Failure> {
    use crate::source::mirror;
    let scratch = spool_dir.join("git-node-refs.git");
    if scratch.exists() {
        tokio::fs::remove_dir_all(&scratch)
            .await
            .map_err(|error| Failure::Internal(error.into()))?;
    }
    let Some(scratch_arg) = scratch.to_str() else {
        return Err(Failure::Internal(anyhow::anyhow!(
            "spool path is not UTF-8: {}",
            scratch.display()
        )));
    };
    exec::run_cmd(
        "git",
        &["init", "--bare", "-q", scratch_arg],
        None,
        &[],
        Duration::from_secs(60),
    )
    .await
    .map_err(git_internal)?;
    let remote = mirror::project_remote(&state.config, app_id);
    exec::run_cmd(
        "git",
        &[
            "-c",
            &format!("http.extraHeader={}", mirror::auth_header(token)),
            &format!("--git-dir={}", scratch.display()),
            "fetch",
            "--quiet",
            &remote,
            "+refs/*:refs/*",
        ],
        None,
        &[],
        Duration::from_secs(300),
    )
    .await
    .map_err(|e| Failure::Internal(anyhow::anyhow!("installed source fetch failed: {e:#}")))?;
    let fetched = git_refs(&scratch).await?;
    let _ = tokio::fs::remove_dir_all(&scratch).await;
    Ok(fetched
        .into_iter()
        .filter(|(name, _)| !is_hidden_ref(name))
        .collect())
}

/// Refs the platform node serves that are never source: hidden operational
/// refs (per-build pins). The fetch pulls them, but the manifest and the
/// comparison carry only real source refs.
fn is_hidden_ref(name: &str) -> bool {
    name.starts_with("refs/noite/")
}

fn git_internal(error: anyhow::Error) -> Failure {
    Failure::Internal(error)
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

#[cfg(test)]
mod tests {
    use crate::api::tests::Harness;
    use crate::service::transfer::import::test_support::*;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use crate::models::AppStatus;
    use crate::testutil::{s3_object_headers, seed_s3_object_bytes_with_headers};

    #[tokio::test]
    async fn import_installs_the_verified_artifact_and_leaves_the_project_held() {
        let (h, endpoint, artifacts, node) = artifact_harness().await;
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

        let d1_cell = crate::service::transfer::export::d1_cell_scope("shop-db");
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

        // Git: the manifest refs are installed on the destination's node
        // repo (the node has no HEAD file; the manifest HEAD is verified
        // against the installed refs at install time).
        let repo = crate::source::identity::repo_name(&dest.id);
        let refs = node.refs("noite", &repo);
        assert_eq!(
            refs.get("refs/heads/main").map(String::as_str),
            Some(source_sha.as_str())
        );
        assert_eq!(
            refs.len(),
            1,
            "only the manifest ref is installed: {refs:?}"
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
            !crate::fleet::supervisor::has_process(&h.state.procs, "shop").await,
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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

    /// The storage sampler measures every project, so a destination that
    /// waited a few minutes for its import carries sampler rows. They are
    /// measurements, not project data, and must not make it "not empty".
    #[tokio::test]
    async fn a_sampled_destination_still_imports() {
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        for sql in [
            "INSERT INTO storage_usage VALUES (?, 0, 0, '2026-12-22T09:00:00Z', '2026-12-22T09:01:00Z')",
            "INSERT INTO storage_usage_attempt VALUES (?, '2026-12-22T09:01:00Z')",
        ] {
            sqlx::query(sql)
                .bind(&dest.id)
                .execute(&h.state.pool)
                .await
                .unwrap();
        }
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        let (status, body) = call_import(&h, &token, &dest, import_body(&endpoint, &receipt)).await;
        assert!(status.is_success(), "{status}: {body}");
    }

    #[tokio::test]
    async fn an_import_for_another_operation_is_refused_before_any_effect() {
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, _artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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

    #[tokio::test]
    async fn a_failed_import_leaves_the_destination_empty_and_held() {
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
    async fn imports_a_refs_only_export_without_a_declared_head() {
        let (h, endpoint, artifacts, node) = artifact_harness().await;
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
        let repo = crate::source::identity::repo_name(&dest.id);
        let refs = node.refs("noite", &repo);
        assert!(refs.contains_key("refs/heads/main"), "{refs:?}");
    }

    /// Real-node export→import (`CELLO_BIN`): a project with branched
    /// history exports to a bundle through the prod path and imports into a
    /// fresh repo with identical refs. Skips without a binary.
    #[tokio::test]
    async fn export_import_round_trip_on_the_real_node() {
        let Some(bin) = crate::source::tests::real_node_bin() else {
            eprintln!(
                "SKIP export/import round trip: set CELLO_BIN to a 0.8 artifacts-host cello binary"
            );
            return;
        };
        let listen = crate::source::tests::free_port();
        let internal = crate::source::tests::free_port();
        let h = Harness::with_config(move |cfg| {
            cfg.source_listen_port = listen;
            cfg.source_internal_port = internal;
        })
        .await;
        // The runner's sealed token must equal the node's operator token.
        let token =
            crate::source::platform::platform_operator_token(&h.state.pool, &h.state.config)
                .await
                .expect("harness token");
        let (s3_endpoint, _s3) = crate::source::tests::spawn_stub_s3().await;
        let (webhook_url, _sink) = crate::source::tests::spawn_sink().await;
        let work = std::env::temp_dir().join(format!("noite-transfer-it-{}", std::process::id()));
        let _node = crate::source::tests::boot_node(
            &bin,
            crate::source::tests::NodeOpts {
                s3_endpoint: &s3_endpoint,
                webhook_url: &webhook_url,
                work: &work,
                token: &token,
                secret: "it-webhook-secret",
                ports: Some((listen, internal)),
            },
        )
        .await;
        let app = h.seed_app("shop-real").await;
        let host = crate::source::client::ArtifactsHost::new(
            &format!("http://127.0.0.1:{internal}"),
            &token,
        );
        let name = crate::source::identity::repo_name(&app.id);
        host.create_repo("noite", &name, "main").await.unwrap();
        // Branched history: two commits on main, one on a feature branch.
        let work = h.dir.join("real-work");
        std::fs::create_dir_all(&work).unwrap();
        git(&h, &work, &["init", "-q", "--initial-branch=main", "."]).await;
        std::fs::write(work.join("a.txt"), "a\n").unwrap();
        git(&h, &work, &["add", "-A"]).await;
        git(&h, &work, &["commit", "-qm", "one"]).await;
        std::fs::write(work.join("b.txt"), "b\n").unwrap();
        git(&h, &work, &["add", "-A"]).await;
        git(&h, &work, &["commit", "-qm", "two"]).await;
        git(&h, &work, &["checkout", "-qb", "feature"]).await;
        std::fs::write(work.join("c.txt"), "c\n").unwrap();
        git(&h, &work, &["add", "-A"]).await;
        git(&h, &work, &["commit", "-qm", "three"]).await;
        let remote = crate::source::client::ArtifactsHost::git_remote(
            &format!("http://127.0.0.1:{listen}"),
            "noite",
            &name,
        );
        // The seed push itself must not block a runtime worker either: the
        // node answers it with bucket reads served from this runtime.
        let remote_push = remote.clone();
        let work_push = work.clone();
        let token_push = token.clone();
        let push = tokio::task::spawn_blocking(move || {
            let token = &token_push;
            std::process::Command::new("git")
                .args([
                    "-c",
                    &format!("http.extraHeader=Authorization: Bearer {token}"),
                    "-c",
                    "http.extraHeader=X-Artifacts-Push-Policy: any",
                    "push",
                    "--quiet",
                    &remote_push,
                    "+refs/heads/main:refs/heads/main",
                    "+refs/heads/feature:refs/heads/feature",
                ])
                .current_dir(&work_push)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .expect("seed push")
        })
        .await
        .expect("push task");
        assert!(
            push.status.success(),
            "seed push: {}",
            String::from_utf8_lossy(&push.stderr)
        );
        // Export through the prod path: node fetch, bundle, stub-S3 upload.
        let spool = h.dir.join("real-spool");
        std::fs::create_dir_all(&spool).unwrap();
        let dest_store = crate::transfer::transfer::Store::new(
            h.state.config.s3_endpoint.clone(),
            "artifact".to_string(),
            "us-east-1".to_string(),
        );
        let dest_keys = crate::transfer::transfer::Keys::runner(&h.state.config);
        let (view, _) = crate::service::transfer::export::export_git(
            &h.state,
            &app,
            &dest_store,
            &dest_keys,
            "git/shop-real.bundle".to_string(),
            &spool,
        )
        .await
        .expect("export from the node");
        assert_eq!(view.state, "exported");
        assert_eq!(view.refs.len(), 2, "both branches travel: {:?}", view.refs);
        // Import into a fresh project repo through the real import-bundle
        // API, then prove the node serves exactly the manifest refs.
        let dest = h.seed_app("shop-real-dest").await;
        let dname = crate::source::identity::repo_name(&dest.id);
        host.create_repo("noite", &dname, "main").await.unwrap();
        let bundle_path = spool.join("round-trip.bundle");
        crate::transfer::transfer::fetch_to_file(
            &dest_store,
            &dest_keys,
            "git/shop-real.bundle",
            &bundle_path,
        )
        .await
        .expect("bundle download");
        let bytes = std::fs::read(&bundle_path).unwrap();
        host.import_bundle("noite", &dname, bytes)
            .await
            .expect("import bundle");
        let installed: std::collections::BTreeMap<String, String> = host
            .list_refs("noite", &dname, None)
            .await
            .expect("list refs")
            .refs
            .into_iter()
            .map(|r| (r.name, r.hash))
            .collect();
        assert_eq!(installed, view.refs, "refs are equal after import");
        let head = view.head.expect("default branch tip is recorded");
        assert!(
            installed.values().any(|sha| sha == &head),
            "the manifest HEAD is a tip of the installed refs"
        );
    }

    #[tokio::test]
    async fn an_empty_git_artifact_clears_a_pre_existing_mirror() {
        let (h, endpoint, artifacts, node) = artifact_harness().await;
        let (receipt, dest, _) = export_fixture(&h, &endpoint, &artifacts).await;
        let token = grant(&h, &["project:deploy"], "project", Some(&dest.id)).await;
        // A source repo orphan from a deleted project with the same id, plus
        // a legacy local mirror dir.
        seed_git(&h, &dest).await;
        let repo = crate::source::identity::repo_name(&dest.id);
        assert!(node.refs("noite", &repo).contains_key("refs/heads/main"));
        let bare = crate::git::git_http::http_bare(&h.state.config, &dest.slug);
        std::fs::create_dir_all(&bare).unwrap();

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
            node.refs("noite", &repo).is_empty(),
            "an empty artifact must not leave the orphan source repo"
        );
        assert!(
            !bare.exists(),
            "an empty artifact must not leave a pre-existing git mirror"
        );
    }
}
