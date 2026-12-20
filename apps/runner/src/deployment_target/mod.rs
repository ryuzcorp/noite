//! Unified Target/Deployment state writer (stack spec §3.1–§3.2, §9.2).
//!
//! The Farol replacement for the `deploy` + `app.last_deploy_sha` split:
//! one `deployment_target` row per production target or preview ref, and one
//! immutable `target_deployment` row per attempt `(target, generation, sha)`.
//! `desired_sha` (what the target wants) and `serving_sha` (what serves
//! traffic) are distinct columns; only the guarded activation moves both,
//! atomically.
//!
//! ```mermaid
//! stateDiagram-v2
//!   [*] --> Queued: advance_desired bumps current_generation
//!   Queued --> Superseded: newer desired_sha coalesced
//!   Queued --> Building: claim_heavy_slot (generation matches)
//!   Building --> Checking: artifact_ready
//!   Checking --> Staging: checks_passed
//!   Staging --> Migrating: candidate_fleet_healthy
//!   Migrating --> Activating: d1_migrations_ok
//!   Migrating --> Failed: migration_error (old route untouched)
//!   Activating --> Serving: route_flipped (generation matches)
//!   Serving --> Superseded: next deployment activated
//!   Serving --> Stopped: operator stop / rollback (pin recorded)
//! ```
//!
//! Route publication lives outside this module. Activation persists the
//! desired edge state in SQL; the existing single publisher (owning
//! `host/edge_table`) is the only route writer. It reads the committed
//! [`store::routable_state`] and enforces the generation at push time (or
//! serializes its push with these target transitions). A `Refused` outcome
//! changes no committed state, so there is nothing for the publisher to
//! pick up — no deployment-captured closure is accepted anywhere here.
//!
//! Parent integration contract:
//!
//! 1. Mount: add `mod deployment_target;` to `apps/runner/src/main.rs`
//!    (alphabetical slot, after `mod db;`). New dependency: none — only
//!    `sqlx`, `chrono`, `uuid`, already in `Cargo.toml`.
//! 2. SQL: execute `schema.targets.sql` at boot after `schema.sql` (the
//!    `app` row it references must exist first), or call
//!    [`store::apply_schema`]. Runs on fresh and existing installs;
//!    idempotent `CREATE TABLE / INDEX IF NOT EXISTS`, no ALTERs, and it
//!    never touches the legacy `deploy` table or `app.last_deploy_sha`.
//! 3. Pipeline: `advance_desired` on each upstream observation (carry the
//!    returned generation through every async stage), `transition` after
//!    each stage, `try_activate` at the route flip, and
//!    `record_pin` / `resume_target` around operator stop/rollback.
//! 4. Publisher: the host adapter's reconciler reads `routable_state` and
//!    pushes the edge to exactly the committed `serving_sha` whose
//!    `serving_generation` is newest — never from a deployment-local
//!    callback. The generation check at push time (or push serialized with
//!    these transitions) is what closes the commit-then-publish race; the
//!    writer side deliberately offers no hook for it.
//! 5. Concurrency: every guarded writer runs `BEGIN IMMEDIATE`
//!    (`ImmediateTx`), so parallel `advance_desired` / `record_pin`
//!    (WAL, pooled connections) serialize instead of colliding on the
//!    DEFERRED lock upgrade. No `pool.begin()` read-then-write path remains
//!    in this module.
//! 6. Live-pipeline comparison: today's `host/deploy.rs` writes
//!    `db::mark_deploy_live` (app/environment `last_deploy_sha` + status)
//!    and pushes the edge table *before* the deploy row reads `success`,
//!    while the automatic-deploy budget folds trailing `deploy` rows
//!    (`host/auto_deploy.rs`) with no generation fence. This module inverts
//!    the write side (generation checked *inside* the activation
//!    transaction; serving pointer and previous-row supersede commit
//!    together) and leaves the push side to the single publisher above —
//!    the two meet only at the committed row.

pub mod status;
pub mod store;

// The reconciler loop (`crate::fleet::reconcile`) and activation publisher consume
// the rest; the writers are live via `farol_*` handlers.
#[allow(unused_imports)]
pub use status::{PinReason, TargetDeployStatus, TargetIntent, TargetKind};
#[allow(unused_imports)]
pub use store::{
    advance_desired, advance_desired_unless_in_flight_assigned, clear_divert_hold,
    clear_divert_holds_for_environment, delete_app_attempt_rows_for, delete_target,
    ensure_preview_target, ensure_production_target, fail_if_queued, failed_orphan_attempts,
    find_void_migration_attempt, force_cancel_attempt, get_deployment, get_divert_hold, get_target,
    in_flight_deployment, list_divert_holds, migration_done, next_queued, open_deployment,
    orphan_eligible, prune_void_migration_attempts, queued_attempts, queued_orphan_budget_ms,
    record_attempt_deploy_id, record_deployed_config_and_clear_hold, record_divert_hold,
    record_migration_done, record_pin, record_void_migration_attempt, resume_target,
    routable_state, served_deployments, supersede_claim, sweep_orphaned_attempts, transition,
    try_activate, ActivationOutcome, AdvanceOutcome, DeploymentTarget, DivertHold,
    FailQueuedOutcome, OrphanRule, OrphanSweep, PinRecord, RoutableState, TargetDeployment,
    TransitionOutcome, VoidMigrationAttempt, ORPHANED_ATTEMPT_PREFIX,
    VOID_MIGRATION_ATTEMPTS_PER_APP,
};
