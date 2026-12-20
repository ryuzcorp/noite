//! Migration quiesce/resume (stack spec §7 phase 4): the durable fence a
//! mover uses to stop every writer, prove the source is at rest, and restore
//! the agreed lifecycle on rollback.
//!
//! The fence row ([`crate::db::fence`]) is the authority. The edge hold and
//! `desired_state='stopped'` are consequences applied in the same transaction,
//! and every writer checks the row (directly or through
//! [`require_writable`]). A spawn additionally checks the in-memory mark set
//! after the row commits, atomically with its claim, so a wake that raced the
//! row cannot start a fleet behind the fence.
//!
//! ## Certification is deliberately fail-closed
//!
//! Cello's plain graceful shutdown exits 0 even when its deadline cuts the
//! drain, and app-controlled log text is not evidence. The pinned runtime
//! instead runs every fleet node with `--require-drain-proof`: it refuses a
//! Handoff stop and exits 0 only after a same-node Preserve drain, durability
//! quiesce, bucket node-log seal and local shutdown, defaulting to exit 4
//! otherwise. Quiesce posts `/shutdown?handoff=preserve` to that node's
//! operator API and trusts only the strict exit 0; a failed request falls back
//! to SIGTERM (a Handoff, exit 4) and never certifies. A `409 fence_incomplete`
//! keeps the project unavailable and a retry reconciles the stop. Do not turn
//! a plain exit code, a killed process, or process absence into a receipt.
//!
//! `resume` is always available for the exact active fence id: it restores the
//! pre-fence edge state and desired intent and releases the row. It is the
//! safe abort, not a certification.

use serde::Serialize;

use crate::api_error::ApiError;
use crate::authority::{self, Access, Resource, Scope};
use crate::db::{self, fence as fence_db};
use crate::host::credentials;
use crate::host::supervisor::{self, StopOutcome};
use crate::models::{AppStatus, DesiredState, WriteGuard};
use crate::AppState;

use super::edge_state::state_hosts;

/// The stable machine codes the fence routes answer with.
pub const CODE_CONFLICT: &str = "fence_conflict";
pub const CODE_MISMATCH: &str = "fence_mismatch";
pub const CODE_NO_FENCE: &str = "no_fence";
pub const CODE_INCOMPLETE: &str = "fence_incomplete";
pub const CODE_QUIESCED: &str = "project_quiesced";
pub const CODE_PENDING: &str = "fence_pending";

/// One fence as the API serves it. `detail` is the precise stop/certification
/// story; `durability` is `certified` only after a supported drain receipt.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FenceReceipt {
    pub project_id: String,
    pub fence_id: String,
    /// `quiescing | quiesced | resuming | resumed`.
    pub state: String,
    /// The edge state the fence captured and resume restores.
    pub prior_state: String,
    /// The desired intent the fence captured and resume restores.
    pub prior_desired: String,
    /// The edge state the fence holds (`held`).
    pub hold_state: String,
    pub started_at: String,
    pub updated_at: String,
    pub quiesced_at: Option<String>,
    pub resumed_at: Option<String>,
    /// What the stop observed: `running | exited | killed | absent | blocked`.
    pub process: String,
    /// `certified | unverified`.
    pub durability: String,
    /// A machine code for a non-200 answer (`fence_incomplete`,
    /// `fence_pending`); absent on a certified receipt.
    pub code: Option<String>,
    /// Whether a retry with the same idempotency key can change the answer.
    pub retryable: bool,
    /// The precise reason the fence is not certified, or the stop story.
    pub detail: String,
    /// The principal that started this fence.
    pub principal_id: String,
}

/// A resume as the API serves it.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResumeReceipt {
    pub project_id: String,
    pub fence_id: String,
    pub state: String,
    pub restored_state: String,
    pub restored_desired: String,
    pub resumed_at: String,
    /// True when this call found the row already resumed (a replay).
    pub replay: bool,
}

/// The quiesce answer: 200 certified, 409 stopped-but-uncertified, 202 still
/// converging.
pub enum QuiesceOutcome {
    Quiesced(FenceReceipt),
    Incomplete(FenceReceipt),
    Pending(FenceReceipt),
}

/// The one admission check every writer shares: a live migration fence
/// refuses the write. The build-only worker (when it lands) must call this
/// before claiming a build, so a stale queued item is refused at admission
/// rather than after a build has written the source.
pub async fn require_writable(pool: &sqlx::SqlitePool, app_id: &str) -> Result<(), ApiError> {
    match fence_db::active(pool, app_id).await {
        Ok(Some(row)) => return Err(quiesced_error(&row)),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(app_id, error = %e, "fence admission read failed");
            return Err(ApiError::internal("project fence state is unavailable"));
        }
    }
    match crate::db::embargo::active(pool, app_id).await {
        Ok(None) => Ok(()),
        Ok(Some(row)) => Err(embargoed_error(&row)),
        Err(e) => {
            tracing::warn!(app_id, error = %e, "embargo admission read failed");
            Err(ApiError::internal(
                "project write embargo state is unavailable",
            ))
        }
    }
}

/// Admission for a full project delete. A fence still owns the source (the
/// same rule as [`require_writable`]); an embargo allows only phases whose
/// destination bytes are settled: `quarantine` (never imported), `aborted`
/// (the abort cleared every effect), `aborting` (an interrupted abort whose
/// effects were all acknowledged), and `released` (ordinary project).
/// `staging`/`staged`/`preparing` still need the explicit abandon/release path
/// first. The phase alone is never proof: every admitted phase also requires
/// zero armed data intents and no owned detached-D1 scratch obligation, and
/// the caller holds the delivery claim plus the project lifecycle lock. A
/// lost acknowledgement, a live task or a suspended cleanup is never proof
/// that the prefixes hold nothing the tenant still owns; no row is cleared to
/// make a delete pass.
pub async fn require_deletable(pool: &sqlx::SqlitePool, app_id: &str) -> Result<(), ApiError> {
    match fence_db::active(pool, app_id).await {
        Ok(Some(row)) => return Err(quiesced_error(&row)),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(app_id, error = %e, "fence admission read failed");
            return Err(ApiError::internal("project fence state is unavailable"));
        }
    }
    match transfer_scratch_obligation(pool, app_id).await {
        Ok(false) => {}
        Ok(true) => {
            return Err(ApiError::conflict_code(
                "transfer_d1_cleanup_pending",
                "an owned detached D1 scratch obligation (cleanup claim, lease or scoped credential) is still present; retry the same-key import cleanup before deleting",
            ));
        }
        Err(e) => {
            tracing::warn!(app_id, error = %e, "delete scratch admission read failed");
            return Err(ApiError::internal(
                "detached D1 cleanup state is unavailable",
            ));
        }
    }
    match crate::db::embargo::get(pool, app_id).await {
        Ok(None) => {}
        // An interrupted abort is deletable once no effect or scratch row is
        // owned; the zero-intent gate below is the proof. The phase does not
        // by itself report success, and no intent/scratch row is cleared here.
        Ok(Some(row))
            if matches!(
                row.phase.as_str(),
                "quarantine" | "aborted" | "aborting" | "released"
            ) => {}
        Ok(Some(row)) => return Err(embargoed_error(&row)),
        Err(e) => {
            tracing::warn!(app_id, error = %e, "embargo admission read failed");
            return Err(ApiError::internal(
                "project write embargo state is unavailable",
            ));
        }
    }
    match crate::db::intent::unsettled(pool, app_id).await {
        Ok(0) => Ok(()),
        Ok(count) => Err(ApiError::conflict_code(
            "transfer_claim_unsettled",
            format!(
                "{count} project data effect(s) still have an unsettled outcome; settle them before deleting"
            ),
        )),
        Err(e) => {
            tracing::warn!(app_id, error = %e, "delete intent admission read failed");
            Err(ApiError::internal(
                "project data intent state is unavailable",
            ))
        }
    }
}

/// Whether any durable detached-D1 obligation names this app: a cleanup
/// claim, the exact transfer cleanup lease scope, or a transfer-scoped
/// credential row. A query error is an error, never "no obligation".
async fn transfer_scratch_obligation(pool: &sqlx::SqlitePool, app_id: &str) -> sqlx::Result<bool> {
    let cleanup: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM transfer_import WHERE project_id = ? AND status = 'cleanup' LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    if cleanup.is_some() {
        return Ok(true);
    }
    let lease: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM transfer_scratch_cleanup \
         WHERE scope LIKE 'transfer:' || ? || ':%' LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    if lease.is_some() {
        return Ok(true);
    }
    let credential: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM main.scoped_credential \
         WHERE scope LIKE 'transfer:' || ? || ':%' LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(credential.is_some())
}

/// The typed `409 project_quiesced` the fence routes and the guarded settings
/// writers share.
fn quiesced_error(row: &fence_db::FenceRow) -> ApiError {
    ApiError::conflict_code(
        CODE_QUIESCED,
        format!(
            "project is quiesced for migration (fence {} is {}); resume it before writing",
            row.fence_id, row.state
        ),
    )
}

/// Surface a guarded settings write (`db::env`, `db::environments`,
/// `service::limits`) exactly as the fence routes do: a live fence is the
/// typed `409 project_quiesced`, a real database failure stays an internal
/// error instead of masquerading as admission.
pub fn write_refusal(error: crate::db::fence::WriteRefusal) -> ApiError {
    match error {
        crate::db::fence::WriteRefusal::Fenced(row) => quiesced_error(row.as_ref()),
        crate::db::fence::WriteRefusal::Embargoed(row) => embargoed_error(row.as_ref()),
        crate::db::fence::WriteRefusal::Sql(e) => ApiError::internal(e.to_string()),
    }
}

/// The typed refusal for a project that is still a transfer destination.
fn embargoed_error(row: &crate::db::embargo::Row) -> ApiError {
    ApiError::conflict_code(
        "project_write_embargoed",
        format!(
            "project is a transfer destination (embargo {} is {} for operation {}); release it before writing",
            row.generation, row.phase, row.operation_key
        ),
    )
}

/// The instance-state gate: `instance:state` on an instance-scoped grant.
/// A project-scoped grant carrying the scope authorizes nothing, and a
/// denied attempt audits without minting rows for arbitrary project strings.
async fn require_instance_state(
    state: &AppState,
    access: &Access,
    action: &str,
    project: &str,
) -> Result<String, ApiError> {
    let project = project.trim();
    let allowed = matches!(access.resource, Resource::Instance)
        && access.allows(Scope::InstanceState, Some(project), None);
    if !allowed {
        let own = match &access.resource {
            Resource::Instance => true,
            Resource::Project { project_id } => project_id == project,
            Resource::Target { project_id, .. } => project_id == project,
        };
        if own && crate::api::auditable_id(project) {
            audit(state, access, action, project, "denied").await;
        }
        return Err(ApiError::forbidden(
            "managing project lifecycle state requires an instance grant with instance:state",
        ));
    }
    Ok(project.to_string())
}

async fn audit(state: &AppState, access: &Access, action: &str, project: &str, outcome: &str) {
    let entry = authority::audit::AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id: Some(project.to_string()),
        target_id: None,
        sha: None,
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = authority::audit::write_audit(&state.pool, &entry).await {
        tracing::warn!(%e, action, "fence audit write failed");
    }
}

#[cfg(test)]
pub(crate) mod test_gate {
    use std::{
        collections::HashMap,
        sync::{Arc, LazyLock},
    };
    use tokio::sync::{Mutex, Notify};

    pub(crate) struct Gate {
        pub(crate) entered: Notify,
        pub(crate) release: Notify,
    }

    static GATES: LazyLock<Mutex<HashMap<String, Arc<Gate>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// Arm the pre-certification barrier for one app; other tests are
    /// untouched because the map is keyed by app id.
    pub(crate) async fn arm(app_id: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            entered: Notify::new(),
            release: Notify::new(),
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
}

#[cfg(test)]
async fn pre_cert_gate(app_id: &str) -> Option<std::sync::Arc<test_gate::Gate>> {
    test_gate::fire(app_id).await
}

fn receipt(
    row: &fence_db::FenceRow,
    process: &str,
    durability: &str,
    retryable: bool,
) -> FenceReceipt {
    FenceReceipt {
        project_id: row.app_id.clone(),
        fence_id: row.fence_id.clone(),
        state: row.state.clone(),
        prior_state: row.prior_state.clone(),
        prior_desired: row.prior_desired.clone(),
        hold_state: row.hold_state.clone(),
        started_at: row.started_at.clone(),
        updated_at: row.updated_at.clone(),
        quiesced_at: row.quiesced_at.clone(),
        resumed_at: row.resumed_at.clone(),
        process: process.to_string(),
        durability: durability.to_string(),
        code: if state_is_quiesced(row) {
            None
        } else if process == "blocked" || process == "running" {
            Some(CODE_PENDING.to_string())
        } else {
            Some(CODE_INCOMPLETE.to_string())
        },
        retryable,
        detail: row.detail.clone(),
        principal_id: row.principal_id.clone(),
    }
}

/// The precise pending reason for retained backend writes. Only a count is
/// reported: keys, buckets, bodies and credentials never enter the receipt.
fn unsettled_detail(count: i64) -> String {
    format!(
        "{count} R2 mutation intent(s) from an earlier backend call are unsettled; their remote outcome must be resolved before certification (resume restores service but does not clear them)"
    )
}

fn state_is_quiesced(row: &fence_db::FenceRow) -> bool {
    row.fence_state() == Some(fence_db::FenceState::Quiesced)
}

/// `POST …/quiesce`: start or reconcile one migration fence.
///
/// Exactly one durable row exists per project. The same idempotency key
/// reconciles it; another key conflicts; a released (resumed) row needs a new
/// key. The stop is non-blocking on a deploy: a busy app answers `202` and a
/// retry finishes the stop. Certification is fail-closed (see the module
/// docs): only a Preserve stop that exits 0 under `--require-drain-proof`
/// certifies; anything else is `409 fence_incomplete` with a precise reason.
pub async fn quiesce(
    state: &AppState,
    access: &Access,
    project: &str,
    idempotency_key: &str,
) -> Result<QuiesceOutcome, ApiError> {
    let project = require_instance_state(state, access, "fence.quiesce", project).await?;
    let key = idempotency_key.trim();
    if key.is_empty() || key.len() > 200 {
        return Err(ApiError::bad("idempotencyKey must be 1..=200 chars"));
    }
    let app = crate::service::projects::resolve_project(&state.pool, &project).await?;
    if crate::service::projects::deleting(&app.id) {
        return Err(ApiError::conflict(
            "the project is being deleted; a fence cannot own its source",
        ));
    }
    // A destination that is still scratch (quarantine/staging/staged/aborting)
    // is not a consistent reverse source. Only a prepared or released
    // destination may request the certified source quiesce; `held` or a
    // missing scratch phase is never that proof.
    match crate::db::embargo::reverse_ineligible(&state.pool, &app.id).await {
        Ok(None) => {}
        Ok(Some(phase)) => {
            audit(state, access, "fence.quiesce", &app.id, "denied").await;
            return Err(ApiError::conflict_code(
                "project_embargo_not_reverse_eligible",
                format!(
                    "project embargo is {phase}; only a prepared or released destination may request a source quiesce for reverse"
                ),
            ));
        }
        Err(e) => {
            tracing::warn!(app_id = %app.id, error = %e, "embargo eligibility read failed");
            return Err(ApiError::internal(
                "project write embargo state is unavailable",
            ));
        }
    }
    let outcome = quiesce_inner(state, access, &app, key).await;
    let word = match &outcome {
        Ok(QuiesceOutcome::Quiesced(_)) => "ok",
        Ok(QuiesceOutcome::Incomplete(_)) | Ok(QuiesceOutcome::Pending(_)) => "pending",
        Err(_) => "failed",
    };
    audit(state, access, "fence.quiesce", &app.id, word).await;
    outcome
}

async fn quiesce_inner(
    state: &AppState,
    access: &Access,
    app: &crate::models::App,
    key: &str,
) -> Result<QuiesceOutcome, ApiError> {
    let fresh = new_fence_id();
    let begun = fence_db::begin(&state.pool, &app.id, &fresh, key, &access.principal_id)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => ApiError::not_found("project not found"),
            other => {
                tracing::warn!(app_id = %app.id, error = %other, "fence begin failed");
                ApiError::internal("project fence write failed")
            }
        })?;
    let row = match begun {
        fence_db::BeginFence::Started(row) => row,
        fence_db::BeginFence::Existing(row) => {
            if row.idem_key != key {
                return Err(ApiError::conflict_code(
                    CODE_CONFLICT,
                    format!(
                        "another quiesce (fence {}) is active for this project; retry with its idempotency key or resume it",
                        row.fence_id
                    ),
                ));
            }
            match row.fence_state() {
                Some(fence_db::FenceState::Quiesced) => {
                    return Ok(QuiesceOutcome::Quiesced(receipt(
                        &row,
                        "exited",
                        "certified",
                        false,
                    )));
                }
                Some(fence_db::FenceState::Resumed) => {
                    return Err(ApiError::conflict_code(
                        CODE_CONFLICT,
                        "this quiesce was already resumed; start a new quiesce with a new idempotency key",
                    ));
                }
                Some(fence_db::FenceState::Resuming) => {
                    return Ok(QuiesceOutcome::Pending(receipt(
                        &row,
                        "blocked",
                        "unverified",
                        true,
                    )));
                }
                // `Quiescing` reconciles below; an unparsable state fails
                // closed like a live row.
                Some(fence_db::FenceState::Quiescing) | None => row,
            }
        }
    };

    // The row committed with the hold and the stop. Re-assert both on every
    // reconcile: the guarded public writers refuse while fenced, but an
    // out-of-band edit must not be able to drift the agreed lifecycle.
    db::set_project_state(
        &state.pool,
        &app.id,
        fence_db::HOLD_STATE,
        &access.principal_id,
    )
    .await
    .map_err(|_| ApiError::internal("state write failed"))?;
    db::patch_app_desired(&state.pool, &app.id, DesiredState::Stopped)
        .await
        .map_err(|_| ApiError::internal("desired-state write failed"))?;
    supervisor::mark_app_fenced(&state.procs, &app.id).await;
    // The hold is what makes the edge serve the state page; rebuild now and
    // never report a push-refused hold as applied.
    crate::host::edge_table::push_routes(&state.pool, &state.config)
        .await
        .map_err(|_| ApiError::internal("edge push failed"))?;
    crate::host::cf_purge::purge_project_hosts(&state.config, &state_hosts(state, app).await).await;

    // The durable row already refuses new admission, but a request it
    // admitted before the row can still spool and only reach an R2 backend
    // later. Take the exclusive side of the per-project mutation gate before
    // the deploy claim and the fleet stop: a mutation already inside its
    // backend call holds the shared side, so this answers the nonblocking
    // pending receipt before anything is stopped and the retry certifies
    // after it drains. Held across the deploy claim, the stop and the
    // certification transition, so no admitted mutation can write between
    // the two; a request that reaches the gate afterwards blocks until this
    // returns and then re-reads the row, refusing without writing.
    let Some(_certifying) = crate::service::mutation_gate::try_certify(&app.id) else {
        let detail =
            "an admitted storage mutation is still completing; retry to certify after it drains";
        let _ = fence_db::note_pending(&state.pool, &app.id, &row.fence_id, detail).await;
        return Ok(QuiesceOutcome::Pending(receipt(
            &reload(state, &app.id, &row.fence_id).await?,
            "blocked",
            "unverified",
            true,
        )));
    };

    // Restart-durable half of the same barrier: an intent row left by an R2
    // child whose result was never definitively known may still settle at the
    // store after certification. Such a row is never cleared by time,
    // process death, a re-read or resume, so check before touching the fleet
    // and report a retryable pending receipt with only an operator-safe count.
    let unsettled = match crate::db::intent::unsettled(&state.pool, &app.id).await {
        Ok(count) => count,
        Err(e) => {
            tracing::warn!(app_id = %app.id, error = %e, "data intent read failed");
            return Err(ApiError::internal(
                "project data intent state is unavailable",
            ));
        }
    };
    if unsettled > 0 {
        let detail = unsettled_detail(unsettled);
        let _ = fence_db::note_pending(&state.pool, &app.id, &row.fence_id, &detail).await;
        return Ok(QuiesceOutcome::Pending(receipt(
            &reload(state, &app.id, &row.fence_id).await?,
            "blocked",
            "unverified",
            true,
        )));
    }

    // One deploy at a time. A running deploy owns the app claim; do not wait
    // on a build inside this call, and do not hold the claim across one.
    let Some(_claim) = crate::host::deploy::claim_owned(&state.deploying, &app.id).await else {
        let detail = "a deploy is in flight; the fence refuses it and a retry stops the fleet";
        let _ = fence_db::note_pending(&state.pool, &app.id, &row.fence_id, detail).await;
        return Ok(QuiesceOutcome::Pending(receipt(
            &reload(state, &app.id, &row.fence_id).await?,
            "blocked",
            "unverified",
            true,
        )));
    };

    let observation = stop_project_fleets(state, app).await;
    if observation.running {
        let detail = "a fleet process is still running under the fence; retry after it exits";
        let _ = fence_db::note_pending(&state.pool, &app.id, &row.fence_id, detail).await;
        return Ok(QuiesceOutcome::Pending(receipt(
            &reload(state, &app.id, &row.fence_id).await?,
            "running",
            "unverified",
            true,
        )));
    }

    // Best-effort truthful status for the UI; the reconcile tick would write
    // the same word once it observes the stopped intent.
    let _ = db::write_app_status(
        &state.pool,
        &app.id,
        AppStatus::Stopped,
        None,
        None,
        WriteGuard::Table,
    )
    .await;
    match drain_certified(observation.app) {
        Ok(()) => {
            // Test barrier: pause after the drain observation and before the
            // certification transition, so a test can interleave a resume or
            // a queued delete at the exact race the review found.
            #[cfg(test)]
            if let Some(gate) = pre_cert_gate(&app.id).await {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            // A delete that started before the fence took the claim is
            // waiting behind us; certifying would let it purge the very
            // prefixes the fence just proved stopped. Reject the receipt and
            // let the delete wake, hit `require_writable`, and clear its
            // marker; the retry then certifies.
            if crate::service::projects::deleting(&app.id) {
                let detail = "a delete started while this fence was stopping; it is refused by the fence and a retry certifies";
                let _ = fence_db::note_pending(&state.pool, &app.id, &row.fence_id, detail).await;
                return Ok(QuiesceOutcome::Pending(receipt(
                    &reload(state, &app.id, &row.fence_id).await?,
                    "blocked",
                    "unverified",
                    true,
                )));
            }
            let detail = "trusted drain proof: exit 0 after required-mode drain, durability quiesce, bucket node-log seal and local shutdown";
            // The certified receipt comes from the guarded transition itself:
            // a resume that moved the row after the stop makes this `None`,
            // and a state we did not transition cannot be reported certified.
            // Defense in depth for a concurrent process: the count and the
            // state transition are one immediate transaction, so no intent
            // armed by another process can slip between the drain observation
            // and the certified receipt.
            match fence_db::mark_quiesced_if_data_clear(
                &state.pool,
                &app.id,
                &row.fence_id,
                detail,
            )
            .await
            .map_err(|_| ApiError::internal("project fence write failed"))?
            {
                fence_db::CertifyOutcome::Certified(certified) => Ok(QuiesceOutcome::Quiesced(
                    receipt(&certified, "exited", "certified", false),
                )),
                fence_db::CertifyOutcome::Unsettled(count) => {
                    let detail = unsettled_detail(count);
                    let _ =
                        fence_db::note_pending(&state.pool, &app.id, &row.fence_id, &detail).await;
                    Ok(QuiesceOutcome::Pending(receipt(
                        &reload(state, &app.id, &row.fence_id).await?,
                        "blocked",
                        "unverified",
                        true,
                    )))
                }
                fence_db::CertifyOutcome::Lost => Err(ApiError::conflict_code(
                    CODE_CONFLICT,
                    "a resume started while the stop was draining; the fence was not certified — resume it or start a new quiesce",
                )),
            }
        }
        Err(reason) => {
            let _ = fence_db::note_pending(&state.pool, &app.id, &row.fence_id, &reason).await;
            Ok(QuiesceOutcome::Incomplete(receipt(
                &reload(state, &app.id, &row.fence_id).await?,
                process_word(observation.app),
                "unverified",
                true,
            )))
        }
    }
}

async fn reload(
    state: &AppState,
    app_id: &str,
    fence_id: &str,
) -> Result<fence_db::FenceRow, ApiError> {
    match fence_db::get(&state.pool, app_id).await {
        Ok(Some(row)) if row.fence_id == fence_id => {
            if row.fence_state() == Some(fence_db::FenceState::Resumed) {
                // A concurrent resume released the fence while this stop was
                // still converging: do not answer with a stale quiescing
                // receipt for a project that is already running again.
                Err(ApiError::conflict_code(
                    CODE_CONFLICT,
                    "the fence was resumed while quiescing; start a new quiesce with a new idempotency key",
                ))
            } else {
                Ok(row)
            }
        }
        Ok(_) => Err(ApiError::internal("project fence vanished")),
        Err(e) => {
            tracing::warn!(app_id, error = %e, "fence read failed");
            Err(ApiError::internal("project fence read failed"))
        }
    }
}

/// Whether one stop is a trustworthy quiesce receipt.
///
/// The only accepted signal is the strict exit status of a runtime spawned
/// with `--require-drain-proof` (every fleet node now is): `waitpid` exits 0
/// only after the required-mode drain, durability quiesce, bucket node-log
/// seal/no-record and local shutdown all completed. Exit 4 (or any other
/// status), a signal, a SIGKILL, or an absent child is never a receipt —
/// process absence does not prove local dirty data is portable, so it needs a
/// previously certified quiesce for the same generation or an explicit
/// reconcile-and-seal path, neither of which this slice invents.
pub fn drain_certified(outcome: StopOutcome) -> Result<(), String> {
    match outcome {
        StopOutcome::Absent => Err(
            "no running child was found; process absence does not prove local dirty data is portable — a prior certified quiesce for the same generation or an explicit reconcile-and-seal is required"
                .to_string(),
        ),
        StopOutcome::Killed => Err(
            "the fleet was SIGKILLed after its stop budget; the runtime did not complete a trusted drain"
                .to_string(),
        ),
        StopOutcome::Exited { code: None, .. } => {
            Err("the runtime was terminated by a signal; durability is unproven".to_string())
        }
        // A same-node Preserve stop of a child spawned with the flag is the
        // only certificate. The runtime refuses Handoff under the flag, and a
        // child adopted without it (a fleet started before the flag became
        // the default) cannot certify even an exit 0.
        StopOutcome::Exited {
            code: Some(0),
            drain_proof: true,
        } => Ok(()),
        StopOutcome::Exited {
            code: Some(0),
            drain_proof: false,
        } => Err(
            "the runtime exited 0, but the fleet was not spawned with --require-drain-proof, so a Handoff or unproven stop cannot certify source quiescence; restart the fleet so it runs the strict drain contract"
                .to_string(),
        ),
        StopOutcome::Exited { code: Some(4), .. } => Err(
            "the runtime reported an incomplete drain (exit 4); durability is unproven"
                .to_string(),
        ),
        StopOutcome::Exited { code: Some(code), .. } => {
            Err(format!("the runtime exited with code {code}; durability is unproven"))
        }
    }
}

fn process_word(outcome: StopOutcome) -> &'static str {
    match outcome {
        StopOutcome::Absent => "absent",
        StopOutcome::Exited { .. } => "exited",
        StopOutcome::Killed => "killed",
    }
}

/// What one `stop_project_fleets` pass observed.
struct StopObservation {
    app: StopOutcome,
    /// A live child (or a spawn claim that resolved to one) still serves the
    /// slug after the stop and the in-flight wait.
    running: bool,
}

/// Stop the production fleet and every preview fleet of one app, wait for
/// spawn claims taken before the fence mark to finish, and verify no live
/// child remains. Holds no mutex across the drain; the caller's app claim is
/// what keeps a deploy out.
async fn stop_project_fleets(state: &AppState, app: &crate::models::App) -> StopObservation {
    let grace = supervisor::StopGrace::for_quiesce(state.config.stop_budget_ms);
    let envs = db::list_environments(&state.pool, &app.id)
        .await
        .unwrap_or_default();
    let env_fleets: Vec<(String, Option<supervisor::PreserveShutdown>)> = envs
        .iter()
        .map(|env| {
            (
                supervisor::env_fleet_key(&app.slug, &env.label),
                env.internal_port.map(|port| supervisor::PreserveShutdown {
                    port,
                    scope_key: credentials::Scope::environment(env).key(),
                }),
            )
        })
        .collect();
    let env_keys: Vec<String> = env_fleets.iter().map(|(key, _)| key.clone()).collect();
    // A quiesce needs Cello's Preserve stop; SIGTERM is a Handoff and a
    // strict node exits 4 there, so the request goes first and only a node
    // that answers it can certify.
    let app_shutdown = app.internal_port.map(|port| supervisor::PreserveShutdown {
        port,
        scope_key: credentials::Scope::app(app).key(),
    });
    let app_outcome = match app_shutdown {
        Some(shutdown) => {
            supervisor::stop_fleet_preserve(&state.procs, &app.slug, grace, shutdown).await
        }
        None => supervisor::stop_fleet(&state.procs, &app.slug, grace).await,
    };
    for (key, shutdown) in env_fleets {
        match shutdown {
            Some(shutdown) => {
                let _ = supervisor::stop_fleet_preserve(&state.procs, &key, grace, shutdown).await;
            }
            None => {
                let _ = supervisor::stop_fleet(&state.procs, &key, grace).await;
            }
        }
    }
    // A spawn claimed before the fence mark can have its child outside the
    // map when the stop ran; wait for every such claim to adopt-and-die or be
    // refused, exactly like delete does before freeing ports.
    supervisor::wait_for_inflight_spawns(&app.slug).await;
    for key in &env_keys {
        supervisor::wait_for_inflight_spawns(key).await;
    }
    let live = supervisor::live_keys(&state.procs).await;
    let running = live.iter().any(|key| {
        key == &app.slug
            || key
                .split_once('.')
                .is_some_and(|(owner, _)| owner == app.slug)
    });
    StopObservation {
        app: app_outcome,
        running,
    }
}

/// Restore the edge route and purge before releasing the in-memory mark: a
/// request that raced the release must still see the fence. Idempotent, so a
/// replay after a failed push runs it again.
async fn restore_released(state: &AppState, app: &crate::models::App) -> Result<(), ApiError> {
    crate::host::edge_table::push_routes(&state.pool, &state.config)
        .await
        .map_err(|_| ApiError::internal("edge push failed"))?;
    crate::host::cf_purge::purge_project_hosts(&state.config, &state_hosts(state, app).await).await;
    supervisor::clear_app_fenced(&state.procs, &app.id).await;
    Ok(())
}

/// `POST …/resume`: release the exact active fence and restore the snapshot.
///
/// A replay with the same fence id returns the stored receipt and re-runs the
/// release side effects (idempotent). Another fence id (an older run, or one
/// for another project) is a conflict. The in-memory mark is cleared only
/// after the row says `resumed`; a crash between the two leaves the row
/// authoritative (fail-closed).
pub async fn resume(
    state: &AppState,
    access: &Access,
    project: &str,
    fence_id: &str,
) -> Result<ResumeReceipt, ApiError> {
    let project = require_instance_state(state, access, "fence.resume", project).await?;
    let fence_id = fence_id.trim();
    if fence_id.is_empty() || fence_id.len() > 64 {
        return Err(ApiError::bad("fenceId is required"));
    }
    let app = crate::service::projects::resolve_project(&state.pool, &project).await?;
    let outcome = resume_inner(state, &app, fence_id).await;
    let word = if outcome.is_ok() { "ok" } else { "failed" };
    audit(state, access, "fence.resume", &app.id, word).await;
    outcome
}

async fn resume_inner(
    state: &AppState,
    app: &crate::models::App,
    fence_id: &str,
) -> Result<ResumeReceipt, ApiError> {
    // Wait for an in-progress export to finish (and for a concurrent quiesce
    // to settle) before restoring the project: a resume during the copy would
    // make the exported fence no longer quiesced.
    let _lifecycle = super::project_lock::acquire(&app.id).await;
    let Some(row) = fence_db::get(&state.pool, &app.id)
        .await
        .map_err(|_| ApiError::internal("project fence read failed"))?
    else {
        return Err(ApiError::conflict_code(
            CODE_NO_FENCE,
            "this project has no migration fence",
        ));
    };
    if row.fence_id != fence_id {
        return Err(ApiError::conflict_code(
            CODE_MISMATCH,
            "fenceId does not match the active fence for this project",
        ));
    }
    if row.fence_state() == Some(fence_db::FenceState::Resumed) {
        // A replay after a resume whose edge push failed must retry the
        // release side effects, not just report success.
        restore_released(state, app).await?;
        return Ok(resume_receipt(&row, true));
    }
    // Enter `resuming`; a concurrent resume that already moved the row is
    // reconciled by reading it back rather than by a second write.
    let moved = fence_db::begin_resume(&state.pool, &app.id, fence_id)
        .await
        .map_err(|_| ApiError::internal("project fence write failed"))?;
    let current = fence_db::get(&state.pool, &app.id)
        .await
        .map_err(|_| ApiError::internal("project fence read failed"))?
        .ok_or_else(|| ApiError::internal("project fence vanished"))?;
    if current.fence_state() == Some(fence_db::FenceState::Resumed) {
        restore_released(state, app).await?;
        return Ok(resume_receipt(&current, true));
    }
    if !moved && current.fence_state() != Some(fence_db::FenceState::Resuming) {
        return Err(ApiError::conflict_code(
            CODE_MISMATCH,
            "the fence moved while resuming; retry with its current fenceId",
        ));
    }
    let restored = fence_db::finish_resume(
        &state.pool,
        &app.id,
        fence_id,
        &current.prior_state,
        &current.prior_desired,
    )
    .await
    .map_err(|_| ApiError::internal("project resume write failed"))?;
    let row = if restored {
        fence_db::get(&state.pool, &app.id)
            .await
            .map_err(|_| ApiError::internal("project fence read failed"))?
            .ok_or_else(|| ApiError::internal("project fence vanished"))?
    } else {
        current
    };
    if row.fence_state() == Some(fence_db::FenceState::Resumed) {
        restore_released(state, app).await?;
        return Ok(resume_receipt(&row, false));
    }
    Err(ApiError::conflict_code(
        CODE_MISMATCH,
        "the fence moved while resuming; retry with its current fenceId",
    ))
}

fn resume_receipt(row: &fence_db::FenceRow, replay: bool) -> ResumeReceipt {
    ResumeReceipt {
        project_id: row.app_id.clone(),
        fence_id: row.fence_id.clone(),
        state: row.state.clone(),
        restored_state: row.prior_state.clone(),
        restored_desired: row.prior_desired.clone(),
        resumed_at: row.resumed_at.clone().unwrap_or_default(),
        replay,
    }
}

fn new_fence_id() -> String {
    crate::models::new_id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_trusted_zero_exit_certifies() {
        assert!(drain_certified(StopOutcome::Exited {
            code: Some(0),
            drain_proof: true
        })
        .is_ok());
        let handoff = drain_certified(StopOutcome::Exited {
            code: Some(0),
            drain_proof: false,
        })
        .expect_err("a child not spawned with the proof cannot certify, even on exit 0");
        assert!(handoff.contains("not spawned with --require-drain-proof"));
        let incomplete = drain_certified(StopOutcome::Exited {
            code: Some(4),
            drain_proof: true,
        })
        .expect_err("exit 4 is not a receipt");
        assert!(incomplete.contains("exit 4"));
        assert!(drain_certified(StopOutcome::Exited {
            code: Some(1),
            drain_proof: true
        })
        .is_err());
        assert!(drain_certified(StopOutcome::Exited {
            code: None,
            drain_proof: true
        })
        .is_err());
        assert!(drain_certified(StopOutcome::Killed).is_err());
        let absent = drain_certified(StopOutcome::Absent).expect_err("absent is not proof");
        assert!(absent.contains("prior certified quiesce"));
    }

    #[test]
    fn process_words_are_distinct_and_truthful() {
        assert_eq!(process_word(StopOutcome::Absent), "absent");
        assert_eq!(
            process_word(StopOutcome::Exited {
                code: Some(0),
                drain_proof: true
            }),
            "exited"
        );
        assert_eq!(process_word(StopOutcome::Killed), "killed");
    }

    #[tokio::test]
    async fn admission_refuses_a_live_fence_and_releases_a_resumed_one() {
        let guard = crate::testutil::TempDir::new("noite-fence-admission");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        let pool = crate::db::connect(&url).await.expect("connect");
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('a', 'a', 'a', 'a.localhost', 'git/a', 's3://noite/fleets/a', 't', 't')",
        )
        .execute(&pool)
        .await
        .expect("seed");
        let _ = fence_db::begin(&pool, "a", "f1", "k1", "svc")
            .await
            .expect("begin");
        let refused = require_writable(&pool, "a").await.expect_err("fenced");
        assert_eq!(
            format!("{refused}"),
            "project is quiesced for migration (fence f1 is quiescing); resume it before writing"
        );
        assert!(fence_db::begin_resume(&pool, "a", "f1").await.unwrap());
        assert!(
            fence_db::finish_resume(&pool, "a", "f1", "active", "running")
                .await
                .unwrap()
        );
        assert!(require_writable(&pool, "a").await.is_ok());
    }

    #[tokio::test]
    async fn delete_admission_needs_settled_bytes_and_no_armed_effect() {
        let guard = crate::testutil::TempDir::new("noite-fence-delete");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        let pool = crate::db::connect(&url).await.expect("connect");
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('d', 'd', 'd', 'd.localhost', 'git/d', 's3://noite/fleets/d', 't', 't')",
        )
        .execute(&pool)
        .await
        .expect("seed");
        let set_phase = |phase: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO project_write_embargo \
                     (app_id, kind, generation, operation_key, phase, created_at, updated_at) \
                     VALUES ('d', 'transfer_destination', 'gen-1', 'op-1', ?, 't', 't') \
                     ON CONFLICT (app_id) DO UPDATE SET phase = excluded.phase",
                )
                .bind(phase)
                .execute(&pool)
                .await
                .expect("embargo");
            }
        };
        for phase in ["quarantine", "aborted", "aborting", "released"] {
            set_phase(phase).await;
            require_deletable(&pool, "d").await.unwrap_or_else(|error| {
                panic!("{phase} with no obligation is deletable: {error:?}")
            });
        }
        for phase in ["staging", "staged", "preparing"] {
            set_phase(phase).await;
            assert!(
                require_deletable(&pool, "d").await.is_err(),
                "{phase} must not take the generic delete"
            );
        }

        // An armed remote outcome refuses at any admitted phase.
        set_phase("aborting").await;
        sqlx::query(
            "INSERT INTO project_data_intent (intent_id, app_id, operation, armed_at) \
             VALUES ('i-1', 'd', 'put', 't')",
        )
        .execute(&pool)
        .await
        .expect("effect");
        match require_deletable(&pool, "d").await.expect_err("unsettled") {
            ApiError::ConflictCode { code, .. } => assert_eq!(code, "transfer_claim_unsettled"),
            other => panic!("an interrupted abort with an armed row must refuse: {other:?}"),
        }
        sqlx::query("DELETE FROM project_data_intent WHERE app_id = 'd'")
            .execute(&pool)
            .await
            .expect("clear test effect");

        // A detached scratch obligation refuses the aborting delete and is
        // not cleared by the admission check itself.
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES ('d', 'op-1', 'p', 'h', 'cleanup', NULL, 't', NULL)",
        )
        .execute(&pool)
        .await
        .expect("scratch claim");
        match require_deletable(&pool, "d").await.expect_err("scratch") {
            ApiError::ConflictCode { code, .. } => assert_eq!(code, "transfer_d1_cleanup_pending"),
            other => panic!("a scratch obligation must refuse: {other:?}"),
        }
        let kept: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM transfer_import WHERE project_id = 'd' AND status = 'cleanup'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kept, 1, "the admission never clears the obligation");
        assert_eq!(
            crate::db::embargo::get(&pool, "d")
                .await
                .unwrap()
                .unwrap()
                .phase,
            "aborting",
            "the phase is unchanged by the refusal"
        );
        sqlx::query("DELETE FROM transfer_import WHERE project_id = 'd'")
            .execute(&pool)
            .await
            .expect("clear test scratch");
        require_deletable(&pool, "d")
            .await
            .expect("an interrupted abort with neither obligation is deletable");

        // A settled phase with an armed effect still refuses.
        set_phase("aborted").await;
        sqlx::query(
            "INSERT INTO project_data_intent (intent_id, app_id, operation, armed_at) \
             VALUES ('i-2', 'd', 'put', 't')",
        )
        .execute(&pool)
        .await
        .expect("effect");
        match require_deletable(&pool, "d").await.expect_err("unsettled") {
            ApiError::ConflictCode { code, .. } => assert_eq!(code, "transfer_claim_unsettled"),
            other => panic!("a settled phase with an armed row must refuse: {other:?}"),
        }
    }
}
