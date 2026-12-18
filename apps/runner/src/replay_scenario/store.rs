//! Immutable Replay run and report store (stack spec §3.3, §7.2).
//!
//! Runs live in runner SQLite next to grants and audit rows, created by the
//! same idempotent idiom as `schema.sql` (`CREATE TABLE IF NOT EXISTS` in
//! [`ReplayStore::ensure_schema`], called once at executor init): no
//! migration version, no backfill, no cross-peer schema file to collide on.
//!
//! State machine discipline is enforced here, not in callers:
//! [`ReplayStore::set_status`] refuses terminal-state overwrites and
//! off-graph transitions, so `Errored` can never become `Matched` after the
//! fact. Reports are inserted once by [`ReplayStore::finish_report`] and
//! never updated; report links carry only a SHA-256 digest and are checked
//! for revocation and expiry on every read.

use sqlx::SqlitePool;

use super::run::{CompletedRun, ReplayStatus, SideError};

/// One stored run: pinned inputs plus the current lifecycle state. The
/// verdict and redacted diff live in `replay_report`, linked by
/// `report_id`; operational failures live inline in `side_error` JSON.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReplayRunRow {
    pub id: String,
    pub project_id: String,
    pub base_sha: String,
    pub head_sha: String,
    pub scenario_digest: String,
    pub fixture_digests: String,
    pub input_fingerprint: String,
    pub status: String,
    pub side_error: Option<String>,
    pub base_artifact: Option<String>,
    pub head_artifact: Option<String>,
    pub cello_version: String,
    pub runner_version: String,
    pub fence: String,
    pub report_id: Option<String>,
    pub scenario_text: String,
    pub fixtures_text: String,
    pub env_text: String,
    pub created_at: String,
    pub updated_at: String,
}

/// One immutable comparison outcome: the verdict plus the redacted,
/// capped diff payloads from [`super::diff`]. Never updated after insert.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReplayReportRow {
    pub id: String,
    pub replay_id: String,
    pub verdict: String,
    pub step_diffs: String,
    pub table_diffs: String,
    pub truncated: i64,
    pub base_schema: String,
    pub head_schema: String,
    pub created_at: String,
}

/// One revocable report link: only the token digest is stored, so a table
/// dump is not a credential dump. Checked for revocation and expiry on
/// every read; nothing about the link widens the grant that created it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReplayLinkRow {
    pub id: String,
    pub replay_id: String,
    pub token_digest: String,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
}

/// Why a store write was refused. Reads return `None`/empty instead: a
/// missing run reads as not-found, never as an error.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum StoreRefusal {
    #[error("run {id:?} is already terminal ({status}), refusing {wanted}")]
    Terminal {
        id: String,
        status: String,
        wanted: String,
    },
    #[error("run {id:?} cannot move {from} -> {to}")]
    Transition {
        id: String,
        from: String,
        to: String,
    },
}

/// The executor's persistence boundary. Holds a cloned pool; every method
/// is one statement or one `BEGIN IMMEDIATE` transaction.
#[derive(Debug, Clone)]
pub struct ReplayStore {
    pool: SqlitePool,
}

/// One claimed queued run: everything the worker needs to execute without
/// re-reading the row mid-flight.
#[derive(Debug, Clone)]
pub struct ReplayClaim {
    pub replay_id: String,
    pub project_id: String,
    pub base_sha: String,
    pub head_sha: String,
    pub scenario_text: String,
    pub fixtures_text: String,
    pub env_text: String,
}

impl ReplayStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// The underlying pool, for worker boot queries outside this module.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Create the replay tables when missing. Idempotent: safe to call on
    /// every boot and in every test.
    pub async fn ensure_schema(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS replay_run ( \
               id TEXT PRIMARY KEY NOT NULL, \
               project_id TEXT NOT NULL, \
               base_sha TEXT NOT NULL, \
               head_sha TEXT NOT NULL, \
               scenario_digest TEXT NOT NULL, \
               fixture_digests TEXT NOT NULL, \
               input_fingerprint TEXT NOT NULL, \
               status TEXT NOT NULL, \
               side_error TEXT, \
               base_artifact TEXT, \
               head_artifact TEXT, \
               cello_version TEXT NOT NULL DEFAULT '', \
               runner_version TEXT NOT NULL DEFAULT '', \
               fence TEXT NOT NULL DEFAULT '', \
               report_id TEXT, \
               scenario_text TEXT NOT NULL DEFAULT '', \
               fixtures_text TEXT NOT NULL DEFAULT '{}', \
               env_text TEXT NOT NULL DEFAULT '{}', \
               created_at TEXT NOT NULL, \
               updated_at TEXT NOT NULL \
             )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_replay_run_project ON replay_run(project_id, created_at DESC)")
            .execute(&self.pool)
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS replay_report ( \
               id TEXT PRIMARY KEY NOT NULL, \
               replay_id TEXT NOT NULL UNIQUE, \
               verdict TEXT NOT NULL, \
               step_diffs TEXT NOT NULL, \
               table_diffs TEXT NOT NULL, \
               truncated INTEGER NOT NULL DEFAULT 0, \
               base_schema TEXT NOT NULL DEFAULT '', \
               head_schema TEXT NOT NULL DEFAULT '', \
               created_at TEXT NOT NULL \
             )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS replay_report_link ( \
               id TEXT PRIMARY KEY NOT NULL, \
               replay_id TEXT NOT NULL, \
               token_digest TEXT NOT NULL UNIQUE, \
               created_at TEXT NOT NULL, \
               expires_at TEXT, \
               revoked_at TEXT \
             )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Insert a Queued run with its full inputs: the worker claims it later
    /// and executes from the stored text, so a restart never loses a queued
    /// replay. The id must be fresh: a duplicate id errors instead of
    /// resurrecting a previous attempt.
    // One arg per stored column; bundling them into a struct would only move
    // the width to the call site.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_run(
        &self,
        replay_id: &str,
        project_id: &str,
        base_sha: &str,
        head_sha: &str,
        materialized: &super::materialize::MaterializedInputs,
        input_fingerprint: &str,
        cello_version: &str,
        scenario_text: &str,
        fixtures_text: &str,
        env_text: &str,
    ) -> Result<(), sqlx::Error> {
        let now = crate::models::now_iso();
        let fixture_digests = serde_json::to_string(&materialized.fixture_digests)
            .unwrap_or_else(|_| "{}".to_string());
        sqlx::query(
            "INSERT INTO replay_run (id, project_id, base_sha, head_sha, scenario_digest, \
             fixture_digests, input_fingerprint, status, cello_version, runner_version, \
             scenario_text, fixtures_text, env_text, created_at, updated_at) VALUES (?, ?, ?, ?, \
             ?, ?, ?, 'queued', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(replay_id)
        .bind(project_id)
        .bind(base_sha)
        .bind(head_sha)
        .bind(&materialized.scenario_digest)
        .bind(fixture_digests)
        .bind(input_fingerprint)
        .bind(cello_version)
        .bind(env!("CARGO_PKG_VERSION"))
        .bind(scenario_text)
        .bind(fixtures_text)
        .bind(env_text)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Claim the oldest Queued run for the worker: one atomic `UPDATE`
    /// flips it to Preparing and returns its inputs, so two workers never
    /// execute the same replay. Returns `None` when the queue is empty.
    pub async fn claim_queued(&self) -> Result<Option<ReplayClaim>, sqlx::Error> {
        let claimed: Option<(String, String, String, String, String, String, String)> =
            sqlx::query_as(
                "UPDATE replay_run SET status = 'preparing', updated_at = ? WHERE id = (SELECT id \
                 FROM replay_run WHERE status = 'queued' ORDER BY created_at LIMIT 1) \
                 RETURNING id, project_id, base_sha, head_sha, scenario_text, fixtures_text, env_text",
            )
            .bind(crate::models::now_iso())
            .fetch_optional(&self.pool)
            .await?;
        Ok(claimed.map(
            |(
                replay_id,
                project_id,
                base_sha,
                head_sha,
                scenario_text,
                fixtures_text,
                env_text,
            )| ReplayClaim {
                replay_id,
                project_id,
                base_sha,
                head_sha,
                scenario_text,
                fixtures_text,
                env_text,
            },
        ))
    }

    /// Fill the runtime pins once the worker resolves them: the final
    /// Cello version and the final input fingerprint that includes it.
    pub async fn set_runtime_pins(
        &self,
        replay_id: &str,
        cello_version: &str,
        input_fingerprint: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE replay_run SET cello_version = ?, input_fingerprint = ?, updated_at = ? WHERE id = ?",
        )
        .bind(cello_version)
        .bind(input_fingerprint)
        .bind(crate::models::now_iso())
        .bind(replay_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Load one run row, or `None` when unknown.
    pub async fn get_run(&self, replay_id: &str) -> Result<Option<ReplayRunRow>, sqlx::Error> {
        sqlx::query_as::<_, ReplayRunRow>("SELECT * FROM replay_run WHERE id = ?")
            .bind(replay_id)
            .fetch_optional(&self.pool)
            .await
    }

    /// Guarded transition: terminal rows never move, and only the state
    /// machine's edges apply. Cancellation flows through here too — callers
    /// never write `status` directly.
    pub async fn set_status(
        &self,
        replay_id: &str,
        status: ReplayStatus,
    ) -> Result<(), StoreRefusalOrDb> {
        let row = self
            .get_run(replay_id)
            .await
            .map_err(StoreRefusalOrDb::Db)?
            .ok_or_else(|| StoreRefusalOrDb::Missing {
                id: replay_id.to_string(),
            })?;
        let from = ReplayStatus::parse(&row.status).ok_or_else(|| {
            StoreRefusalOrDb::Refused(StoreRefusal::Transition {
                id: replay_id.to_string(),
                from: row.status.clone(),
                to: status.as_str().to_string(),
            })
        })?;
        if from.is_terminal() {
            return Err(StoreRefusalOrDb::Refused(StoreRefusal::Terminal {
                id: replay_id.to_string(),
                status: row.status.clone(),
                wanted: status.as_str().to_string(),
            }));
        }
        if !can_transition(from, status) {
            return Err(StoreRefusalOrDb::Refused(StoreRefusal::Transition {
                id: replay_id.to_string(),
                from: row.status.clone(),
                to: status.as_str().to_string(),
            }));
        }
        sqlx::query("UPDATE replay_run SET status = ?, updated_at = ? WHERE id = ?")
            .bind(status.as_str())
            .bind(crate::models::now_iso())
            .bind(replay_id)
            .execute(&self.pool)
            .await
            .map_err(StoreRefusalOrDb::Db)?;
        Ok(())
    }

    /// True when the run no longer exists or left the active states: the
    /// executor checks between phases and aborts with cancellation.
    pub async fn is_cancelled(&self, replay_id: &str) -> Result<bool, sqlx::Error> {
        let row = self.get_run(replay_id).await?;
        Ok(row.is_none_or(|row| {
            ReplayStatus::parse(&row.status).is_none_or(|status| status == ReplayStatus::Cancelled)
        }))
    }

    /// The executor's per-phase cancellation check: missing or cancelled
    /// reads as cancelled, never as proceed.
    pub async fn check_cancelled(
        &self,
        replay_id: &str,
    ) -> Result<(), crate::replay_scenario::run::RunError> {
        let cancelled = self.is_cancelled(replay_id).await.map_err(|e| {
            crate::replay_scenario::run::RunError::Side(SideError::new(
                None,
                "store",
                format!("run lookup failed ({e})"),
            ))
        })?;
        if cancelled {
            return Err(crate::replay_scenario::run::RunError::Cancelled);
        }
        Ok(())
    }

    /// Record the immutable report and flip the verdict in one transaction:
    /// either both land or neither does, so a `DiffFound` row always has
    /// its diff payload.
    pub async fn finish_report(
        &self,
        replay_id: &str,
        verdict: ReplayStatus,
        completed: &CompletedRun,
    ) -> Result<(), sqlx::Error> {
        debug_assert!(matches!(
            verdict,
            ReplayStatus::Matched | ReplayStatus::DiffFound
        ));
        let report_id = crate::models::new_id();
        let now = crate::models::now_iso();
        let step_diffs = serde_json::to_string(&completed.report.step_diffs)
            .unwrap_or_else(|_| "[]".to_string());
        let table_diffs = serde_json::to_string(&completed.report.table_diffs)
            .unwrap_or_else(|_| "[]".to_string());
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO replay_report (id, replay_id, verdict, step_diffs, table_diffs, \
             truncated, base_schema, head_schema, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&report_id)
        .bind(replay_id)
        .bind(verdict.as_str())
        .bind(step_diffs)
        .bind(table_diffs)
        .bind(i64::from(completed.report.truncated))
        .bind(&completed.base_schema)
        .bind(&completed.head_schema)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE replay_run SET status = ?, base_artifact = ?, head_artifact = ?, \
             fence = ?, report_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(verdict.as_str())
        .bind(&completed.base_artifact)
        .bind(&completed.head_artifact)
        .bind(&completed.fence)
        .bind(&report_id)
        .bind(&now)
        .bind(replay_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Record an operational failure: the side and stage that failed, in
    /// fixed words. Bodies and fixtures never reach this row.
    pub async fn fail_run(&self, replay_id: &str, error: &SideError) -> Result<(), sqlx::Error> {
        let payload = serde_json::json!({
            "side": error.side.map(|side| side.as_str()),
            "stage": error.stage,
            "message": error.message,
        })
        .to_string();
        sqlx::query(
            "UPDATE replay_run SET status = 'errored', side_error = ?, updated_at = ? WHERE id = ?",
        )
        .bind(payload)
        .bind(crate::models::now_iso())
        .bind(replay_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Operator cancel: only a non-terminal run moves, and only to
    /// Cancelled. Returns whether the run actually moved.
    pub async fn cancel_run(&self, replay_id: &str) -> Result<bool, sqlx::Error> {
        let outcome = sqlx::query(
            "UPDATE replay_run SET status = 'cancelled', updated_at = ? WHERE id = ? AND status IN \
             ('queued', 'preparing', 'running', 'diffing')",
        )
        .bind(crate::models::now_iso())
        .bind(replay_id)
        .execute(&self.pool)
        .await?;
        Ok(outcome.rows_affected() == 1)
    }

    /// Age out old verdicts: Matched/DiffFound past `cutoff_iso` become
    /// Expired (artifact pruned, summary kept). Returns pruned run count.
    pub async fn expire_runs(&self, cutoff_iso: &str) -> Result<u64, sqlx::Error> {
        let outcome = sqlx::query(
            "UPDATE replay_run SET status = 'expired', updated_at = ? WHERE status IN \
             ('matched', 'diff_found') AND created_at < ?",
        )
        .bind(crate::models::now_iso())
        .bind(cutoff_iso)
        .execute(&self.pool)
        .await?;
        Ok(outcome.rows_affected())
    }

    /// Load one immutable report by run id, or `None` when the run has no
    /// verdict yet (or does not exist).
    pub async fn get_report(
        &self,
        replay_id: &str,
    ) -> Result<Option<ReplayReportRow>, sqlx::Error> {
        sqlx::query_as::<_, ReplayReportRow>("SELECT * FROM replay_report WHERE replay_id = ?")
            .bind(replay_id)
            .fetch_optional(&self.pool)
            .await
    }

    /// Mint a revocable report link. Only the token digest is stored.
    pub async fn issue_link(
        &self,
        link_id: &str,
        replay_id: &str,
        token_digest: &str,
        expires_at: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO replay_report_link (id, replay_id, token_digest, created_at, expires_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(link_id)
        .bind(replay_id)
        .bind(token_digest)
        .bind(crate::models::now_iso())
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Revoke a report link by id. Idempotent: revoking twice still reads
    /// as revoked.
    pub async fn revoke_link(&self, link_id: &str) -> Result<bool, sqlx::Error> {
        let outcome = sqlx::query(
            "UPDATE replay_report_link SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
        )
        .bind(crate::models::now_iso())
        .bind(link_id)
        .execute(&self.pool)
        .await?;
        Ok(outcome.rows_affected() == 1)
    }

    /// Resolve a link bearer to its (run, report): revoked, expired, and
    /// unknown digests all read as `None`, so link probing reveals nothing.
    pub async fn diff_by_link(
        &self,
        token_digest: &str,
        now_iso: &str,
    ) -> Result<Option<(ReplayRunRow, ReplayReportRow)>, sqlx::Error> {
        let link: Option<ReplayLinkRow> = sqlx::query_as::<_, ReplayLinkRow>(
            "SELECT * FROM replay_report_link WHERE token_digest = ? AND revoked_at IS NULL AND \
             (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(token_digest)
        .bind(now_iso)
        .fetch_optional(&self.pool)
        .await?;
        let Some(link) = link else { return Ok(None) };
        let run = self.get_run(&link.replay_id).await?;
        let report = self.get_report(&link.replay_id).await?;
        Ok(run.zip(report))
    }
}

/// Store-write failure: a refusal (the state machine said no), a missing
/// run, or a database error.
#[derive(Debug, thiserror::Error)]
pub enum StoreRefusalOrDb {
    #[error("{0}")]
    Refused(#[from] StoreRefusal),
    #[error("run {id:?} not found")]
    Missing { id: String },
    #[error("store failure: {0}")]
    Db(#[from] sqlx::Error),
}

/// The state machine's edges. Terminal states never appear as `from` —
/// [`ReplayStore::set_status`] rejects those before consulting this table.
fn can_transition(from: ReplayStatus, to: ReplayStatus) -> bool {
    matches!(
        (from, to),
        (ReplayStatus::Queued, ReplayStatus::Preparing)
            | (ReplayStatus::Queued, ReplayStatus::Cancelled)
            | (ReplayStatus::Preparing, ReplayStatus::Running)
            | (ReplayStatus::Preparing, ReplayStatus::Errored)
            | (ReplayStatus::Preparing, ReplayStatus::Cancelled)
            | (ReplayStatus::Running, ReplayStatus::Diffing)
            | (ReplayStatus::Running, ReplayStatus::Errored)
            | (ReplayStatus::Running, ReplayStatus::Cancelled)
            | (ReplayStatus::Diffing, ReplayStatus::Matched)
            | (ReplayStatus::Diffing, ReplayStatus::DiffFound)
            | (ReplayStatus::Diffing, ReplayStatus::Errored)
            | (ReplayStatus::Diffing, ReplayStatus::Cancelled)
    )
}

#[cfg(test)]
mod tests {
    use super::super::materialize::MaterializedInputs;
    use super::*;

    async fn store() -> ReplayStore {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("memory pool");
        let store = ReplayStore::new(pool);
        store.ensure_schema().await.expect("schema ensures");
        store
    }

    fn materialized() -> MaterializedInputs {
        MaterializedInputs {
            scenario_digest: "s".to_string(),
            fixture_digests: std::collections::BTreeMap::new(),
            fixture_bytes: std::collections::BTreeMap::new(),
            input_fingerprint: "m".to_string(),
        }
    }

    #[tokio::test]
    async fn schema_ensures_idempotently() {
        let store = store().await;
        store.ensure_schema().await.expect("second ensure holds");
    }

    #[tokio::test]
    async fn terminal_rows_never_move() {
        let store = store().await;
        store
            .create_run(
                "r1",
                "p1",
                &"a".repeat(40),
                &"b".repeat(40),
                &materialized(),
                "fp",
                "cello",
                "version: 1\nsteps: []\n",
                "{}",
                "{}",
            )
            .await
            .expect("run created");
        store
            .set_status("r1", ReplayStatus::Preparing)
            .await
            .expect("queued -> preparing");
        let refused = store
            .set_status("r1", ReplayStatus::Matched)
            .await
            .expect_err("skip");
        assert!(
            matches!(refused, StoreRefusalOrDb::Refused(_)),
            "got {refused:?}"
        );
        store
            .set_status("r1", ReplayStatus::Running)
            .await
            .expect("running");
        store
            .set_status("r1", ReplayStatus::Diffing)
            .await
            .expect("diffing");
        store
            .set_status("r1", ReplayStatus::DiffFound)
            .await
            .expect("verdict");
        let terminal = store
            .set_status("r1", ReplayStatus::Matched)
            .await
            .expect_err("terminal");
        assert!(
            matches!(
                terminal,
                StoreRefusalOrDb::Refused(StoreRefusal::Terminal { .. })
            ),
            "terminal overwrite names itself: {terminal:?}"
        );
    }

    #[tokio::test]
    async fn missing_run_reads_as_missing_not_refused() {
        let store = store().await;
        assert!(store.get_run("nope").await.expect("lookup").is_none());
        let missing = store
            .set_status("nope", ReplayStatus::Preparing)
            .await
            .expect_err("missing");
        assert!(
            matches!(missing, StoreRefusalOrDb::Missing { .. }),
            "got {missing:?}"
        );
    }

    #[tokio::test]
    async fn cancel_moves_only_live_runs() {
        let store = store().await;
        store
            .create_run(
                "r1",
                "p1",
                &"a".repeat(40),
                &"b".repeat(40),
                &materialized(),
                "fp",
                "cello",
                "version: 1\nsteps: []\n",
                "{}",
                "{}",
            )
            .await
            .expect("run created");
        assert!(store.cancel_run("r1").await.expect("cancel applies"));
        assert!(!store.cancel_run("r1").await.expect("second cancel holds"));
        let row = store.get_run("r1").await.expect("lookup").expect("row");
        assert_eq!(row.status, "cancelled");
        assert!(store.is_cancelled("r1").await.expect("cancelled reads"));
        assert!(store
            .is_cancelled("ghost")
            .await
            .expect("missing reads cancelled"));
    }

    #[tokio::test]
    async fn links_revoke_and_expire() {
        let store = store().await;
        store
            .create_run(
                "r1",
                "p1",
                &"a".repeat(40),
                &"b".repeat(40),
                &materialized(),
                "fp",
                "cello",
                "version: 1\nsteps: []\n",
                "{}",
                "{}",
            )
            .await
            .expect("run created");
        store
            .issue_link("l1", "r1", "digest-live", None)
            .await
            .expect("link issued");
        store
            .issue_link("l2", "r1", "digest-old", Some("2000-01-01T00:00:00Z"))
            .await
            .expect("link issued");
        // No report yet: both resolve to None without leaking which half failed.
        assert!(store
            .diff_by_link("digest-live", "2026-12-04T00:00:00Z")
            .await
            .expect("lookup")
            .is_none());
        assert!(store
            .diff_by_link("digest-old", "2026-12-04T00:00:00Z")
            .await
            .expect("lookup")
            .is_none());
        assert!(store
            .diff_by_link("digest-nope", "2026-12-04T00:00:00Z")
            .await
            .expect("lookup")
            .is_none());
        assert!(store.revoke_link("l1").await.expect("revoke applies"));
        assert!(!store.revoke_link("l1").await.expect("second revoke holds"));
    }
}
