//! Transfer import resumption: abort, claims, and resumability.
//!
//! [`super::import_apply`] runs one install attempt; this module owns the
//! claim lifecycle that makes attempts resumable: proving a stale run
//! reclaimable, settling `cleanup` claims, completing installs, clearing
//! destinations, and the `abandon` abort path (fronted by
//! [`super::import`]).

use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::api_error::ApiError;
use crate::authority::{self, Access};
use crate::db;
use crate::host::{exec, s3};
use crate::models::{App, AppLimit, ProjectEdge};
use crate::transfer::transfer::{self as storage, Keys, Store};
use crate::transfer::transfer_d1::{self, ScratchGrant};
use crate::AppState;

use super::export::ProjectDoc;
use super::import::{
    arm_cleanup_effect, audit, clear_effect, db_internal, scratch_pending_error, unresolved_error,
    unsettled_error, Claim, ClaimError, Failure, ImportReceipt, Terminal, STALE_RUNNING_SECS,
};
use super::import_apply::settle_attempt;
use super::import_plan::{d1_operation_id, d1_scratch_prefix, d1_scratch_scope, EMPTY_SQL};

/// The stale-resume proof. It runs inside the claim's `BEGIN IMMEDIATE`
/// transaction, so a concurrent activation, fence or newer claim is seen
/// atomically with the token reset. Refusal keeps the destination bytes.
pub(crate) async fn prove_resumable(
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
pub(crate) async fn claim(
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
pub(crate) async fn settle_cleanup_claim(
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
        if let Err(error) = crate::credentials::transfer_scratch_identity(&state.config, row) {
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
        if let Err(error) = crate::credentials::transfer_scratch_identity(&state.config, &row) {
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
            crate::credentials::release_transfer_scratch(&state.pool, &state.config, &scope).await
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
                    let _ = crate::credentials::sweep(&state.pool, &state.config).await;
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
pub(crate) async fn mark_cleanup(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    key: &str,
    token: &str,
) -> bool {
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
pub(crate) async fn complete(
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
    let receipt_sha256 = crate::replay::hex_digest(hasher.finalize().as_slice());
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

/// Clear the destination's portable state: its fleet prefix and its source
/// repo on the platform node (plus the git S3 prefix and any legacy local
/// mirror). Used after a failed install and on abandon; a proven-clean
/// stale resume never calls it.
///
/// Each deletion phase is one armed effect, and the row is cleared only after
/// that phase's own awaited call succeeded and the result was verified. A list,
/// a timeout or a lost acknowledgement never stands in for the delete reply:
/// the effect stays armed, `finish_abort` refuses, and the guarded delete stays
/// closed.
pub(crate) async fn clear_destination(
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
    // The node repo delete converges an absent repo the same way, so a retry
    // cannot strand a half-cleared destination.
    crate::source::platform::delete_repo(&state.pool, &state.config, &app.id)
        .await
        .map_err(Failure::Internal)?;
    // The S3 git prefix (uploads, plus pre-upgrade leftovers) and any legacy
    // local mirror must be empty: prove the outcome before acknowledging the
    // cleanup effect.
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
    let mirror = crate::git::git_http::http_bare(&state.config, &app.slug);
    if mirror.exists() {
        tokio::fs::remove_dir_all(&mirror)
            .await
            .map_err(|error| Failure::Internal(error.into()))?;
    }
    clear_effect(state, &git).await?;
    Ok(())
}

/// A fresh import requires no objects under the destination fleet or git
/// prefixes. The database half is checked inside the claim transaction.
pub(crate) async fn destination_storage_dirty(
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

pub(crate) fn split_fleet_bucket(uri: &str) -> Result<(&str, &str), Failure> {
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::import::ImportBody;
    use super::super::import_apply::{fail_before_install, import_inner};
    use super::*;
    use crate::service::transfer::import::test_support::*;

    use axum::http::StatusCode;
    use serde_json::json;

    use crate::api::tests::Harness;
    use crate::authority::{Resource, Scope};
    use crate::config::{TransferDestination, TransferScratch};
    use crate::credentials::Credentials;
    use crate::testutil::spawn_stateful_s3_stub;

    /// Create the destination's repo on the fake platform node, standing in
    /// for the "initialized git" of the old world (which wrote a legacy
    /// bucket manifest no code writes anymore).
    async fn init_node_repo(h: &Harness, app: &crate::models::App) {
        let host = crate::source::platform::host_client(&h.state.pool, &h.state.config)
            .await
            .expect("platform client");
        let name = crate::source::identity::repo_name(&app.id);
        host.create_repo(crate::source::identity::NAMESPACE, &name, "main")
            .await
            .expect("node repo");
    }

    #[tokio::test]
    async fn a_stale_running_claim_cannot_clear_unproven_destination_state() {
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        // Dirtiness still comes from the S3 fleet object; the node repo
        // stands in for the initialized git of the old world (no legacy
        // bucket manifest is ever written anymore).
        seed(
            &h.s3_objects,
            "fleets/shop/cells/cell-a/state/99999999.sst",
            "partial",
            &[("content-type", "application/octet-stream")],
        );
        init_node_repo(&h, &dest).await;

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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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

    #[tokio::test]
    async fn abandon_requires_the_matching_embargo_operation() {
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, node) = artifact_harness().await;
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
        // The dead run left one object and initialized the mirror (local
        // bare plus node repo — never a legacy bucket manifest).
        seed(
            &h.s3_objects,
            "fleets/shop/cells/cell-a/state/dead.sst",
            "partial",
            &[("content-type", "application/octet-stream")],
        );
        let bare = crate::git::git_http::http_bare(&h.state.config, &dest.slug);
        std::fs::create_dir_all(&bare).unwrap();
        init_node_repo(&h, &dest).await;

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
            !crate::git::git_http::http_bare(&h.state.config, "shop").exists(),
            "partial mirror cleared"
        );
        assert!(
            node.refs(
                "noite",
                &crate::source::identity::repo_name(&dest.id)
            )
            .is_empty(),
            "the orphan node repo is deleted"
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
        let (h, endpoint, artifacts, _node) = artifact_harness().await;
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
}
