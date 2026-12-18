//! Noite Workflows v2.1 (stack spec §8.1): standalone `noite.ci.yaml` runs,
//! runner-enforced required checks, and strict GHA migration.
//!
//! ```mermaid
//! stateDiagram-v2
//!   [*] --> Queued: queue_run (sha pinned, jobs recorded)
//!   Queued --> Running: claim_next_queued (single worker)
//!   Queued --> Cancelled: cancel (operator/agent)
//!   Running --> Passed: all jobs green (check passes recorded)
//!   Running --> Failed: job failed / timed out / cancelled build
//!   Running --> Cancelled: cancel (permit released on drop)
//!   Passed --> [*]
//!   Failed --> [*]
//!   Cancelled --> [*]
//! ```
//!
//! Only the guarded writers in [`run`] move a row between these states, and
//! every terminal write is final. A rerun never revives a closed row: it
//! queues a fresh attempt with the same immutable inputs (re-running a
//! comparison executes a fresh attempt from clean state, like Replay).
//!
//! Required checks (§8.1) are branch protection on the runner: the policy
//! lives in SQLite ([`checks`]), never in the repo YAML, so a branch cannot
//! bypass gates by editing its workflow file. Only a recorded pass for the
//! exact SHA under the current policy satisfies
//! [`checks::promotion_allowed`], which the deploy pipeline consults before
//! it stages a candidate. Statuses back to GitHub ([`status`]) always name
//! the pinned trigger SHA, never the moving branch tip.

pub mod checks;
pub mod migrate;
pub mod run;
pub mod spec;
pub mod status;

// Re-exported for API/MCP callers (same `#[allow]` idiom as
// `deployment_target`: the modules are the primary path).
#[allow(unused_imports)]
pub use checks::GateVerdict;
#[allow(unused_imports)]
pub use migrate::{translate_gha, MigrateError};
#[allow(unused_imports)]
pub use run::{WorkflowStatus, WorkflowTrigger};
#[allow(unused_imports)]
pub use spec::{parse_ci_yaml, StandaloneSpec};
#[allow(unused_imports)]
pub use status::{for_check, state_for_conclusion, statuses_for_jobs, CommitState, CommitStatus};

/// Idempotent DDL for every table this module owns. Called per request next
/// to the guarded writers (the `ensure_trigger_schema` idiom), so no boot
/// ordering change is needed: fresh and existing installs converge.
pub static WORKFLOW_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS workflow_run ( \
     id TEXT PRIMARY KEY NOT NULL, \
     project_id TEXT NOT NULL, \
     sha TEXT NOT NULL, \
     trigger TEXT NOT NULL, \
     pr_number INTEGER, \
     commit_sha TEXT NOT NULL, \
     workflow_name TEXT, \
     jobs TEXT NOT NULL DEFAULT '[]', \
     status TEXT NOT NULL DEFAULT 'queued', \
     conclusion TEXT, \
     log TEXT NOT NULL DEFAULT '', \
     created_at TEXT NOT NULL, \
     updated_at TEXT NOT NULL \
   ); \
   CREATE INDEX IF NOT EXISTS idx_workflow_run_project \
     ON workflow_run(project_id, created_at DESC); \
   CREATE INDEX IF NOT EXISTS idx_workflow_run_status \
     ON workflow_run(status, created_at DESC); \
   CREATE TABLE IF NOT EXISTS workflow_required_check ( \
     project_id TEXT NOT NULL, \
     name TEXT NOT NULL, \
     created_at TEXT NOT NULL, \
     PRIMARY KEY (project_id, name) \
   ); \
   CREATE TABLE IF NOT EXISTS workflow_check_pass ( \
     project_id TEXT NOT NULL, \
     sha TEXT NOT NULL, \
     check_name TEXT NOT NULL, \
     run_id TEXT NOT NULL, \
     recorded_at TEXT NOT NULL, \
     PRIMARY KEY (project_id, sha, check_name) \
   ); \
   CREATE INDEX IF NOT EXISTS idx_workflow_check_pass_run \
     ON workflow_check_pass(run_id); \
   CREATE TABLE IF NOT EXISTS workflow_idempotency ( \
     project_id TEXT NOT NULL, \
     idem_key TEXT NOT NULL, \
     run_id TEXT NOT NULL, \
     created_at TEXT NOT NULL, \
     PRIMARY KEY (project_id, idem_key) \
   );";

/// Apply every table this module owns. Idempotent; safe per request.
/// Multi-statement DDL runs through `raw_sql` (one `query` would prepare
/// only the first statement).
pub async fn apply_schema(pool: &sqlx::SqlitePool) -> sqlx::Result<()> {
    sqlx::raw_sql(WORKFLOW_SCHEMA).execute(pool).await?;
    Ok(())
}
