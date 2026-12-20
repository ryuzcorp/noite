//! Project write embargo (stack spec §7 move destinations).
//!
//! A destination project is created with one durable row that makes it
//! never-writable until an explicit release. The row is deliberately separate
//! from `project_fence`: a fence certifies a *source* stop, while an embargo
//! proves a *destination* has admitted no writer since its app row landed.
//!
//! Every blocking phase (`quarantine`, `staging`, `staged`, `preparing`,
//! `aborting`, `aborted`) refuses writers; only `released` opens the project.
//! A malformed phase fails closed. The row is created in the same transaction
//! as the app row by the create slice, so no observer can see a default-active
//! destination before its guard.
//!
//! No expiry, timeout, missing row or stale token authorizes cleanup or a
//! native restore. A stage effect is settled only by a definitive
//! acknowledgement; a lost response or restart leaves its
//! `project_data_intent` row in place, and an abort refuses to delete while any
//! such effect is unsettled.
//!
//! ## Release is not a direct CAS
//!
//! There is deliberately no `preparing -> released` transition here. A future
//! release must consume, inside one already-open transaction, the exact
//! projection tuple (project id, operation id, guard generation, staged
//! receipt digest, target id, serving attempt id, generation, serving sha,
//! structural manifestSha256, expected domain/zone proof), require the
//! projection's `Verified`/`VerifiedNoConfig` association with no issues and
//! exact expected bindings, and pair it with runner-owned Cello
//! activation/publish evidence bound to the same serving attempt. A
//! structural projection alone never proves live runtime, and no expiry path
//! may authorize restore. General writers stay embargoed until the guarded
//! adoption receipt/replay; the source stays fenced.

use sqlx::{Sqlite, SqlitePool};

/// One project's durable embargo row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Row {
    pub kind: String,
    pub operation_key: String,
    pub generation: String,
    pub phase: String,
    pub claim_token: Option<String>,
    pub abort_token: Option<String>,
}

impl Row {
    /// Whether this row refuses writers. Only the explicit `released` phase
    /// opens a project; a malformed value is a live hold.
    pub fn blocks_writers(&self) -> bool {
        self.phase != "released"
    }
}

const SELECT: &str = "SELECT kind, operation_key, generation, phase, claim_token, abort_token \
     FROM project_write_embargo WHERE app_id = ?";

/// Load one row through any executor (a pool, or the transaction a guarded
/// settings write already holds).
pub(crate) async fn blocking<'e, E>(db: E, app_id: &str) -> sqlx::Result<Option<Row>>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, Row>(SELECT)
        .bind(app_id)
        .fetch_optional(db)
        .await?;
    Ok(row.filter(Row::blocks_writers))
}

/// The row only when it still blocks writers.
pub(crate) async fn active(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Option<Row>> {
    blocking(pool, app_id).await
}

/// The row in any phase, including `released`. Callers must not treat a
/// missing row as a claim that a create was plain; a pending identity with no
/// row is exactly what the create adoption check refuses.
pub(crate) async fn get(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Option<Row>> {
    sqlx::query_as::<_, Row>(SELECT)
        .bind(app_id)
        .fetch_optional(pool)
        .await
}

const RETURNING: &str =
    "RETURNING kind, operation_key, generation, phase, claim_token, abort_token";

/// Admit destination writes after a staged artifact. Only `staged` at the
/// exact artifact sha can become `preparing`; from here an abort is no longer
/// available and reverse is required.
#[cfg(test)] // wired by the inbound release slice; only the tests below drive it so far
pub(crate) async fn begin_prepare(
    pool: &SqlitePool,
    app_id: &str,
    generation: &str,
    expected_sha: &str,
) -> sqlx::Result<Option<Row>> {
    let now = crate::models::now_iso();
    sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(format!(
        "UPDATE project_write_embargo SET phase = 'preparing', prepared_at = ?, updated_at = ? \
         WHERE app_id = ? AND generation = ? AND phase = 'staged' AND staged_sha = ? \
         {RETURNING}"
    )))
    .bind(&now)
    .bind(&now)
    .bind(app_id)
    .bind(generation)
    .bind(expected_sha)
    .fetch_optional(pool)
    .await
}

/// What a begin-abort found. `Unsettled` is a deliberate refusal, not a
/// cleanup permission: every armed staging effect row, including the
/// caller's own, means the abort has no proof that the destination is
/// quiescent.
#[derive(Debug)]
pub(crate) enum AbortOutcome {
    Aborting(Row),
    /// One or more staging effect rows are still armed.
    Unsettled(i64),
    /// No embargo row exists; a deleted/missing row is never proof.
    Missing,
    /// The exact operation/generation/claim did not match, or the phase is
    /// not `staging`/`aborting` (a successful `staged` copy needs release).
    Refused,
}

/// Take the destination for abort.
///
/// One immediate transaction moves `staging -> aborting` under the exact
/// operation, generation and claim token. That CAS is what stops any further
/// staging effect: [`crate::db::intent::arm_staging`] requires `staging` and
/// the same token, so a later write refuses. Any armed row — including this
/// attempt's own — refuses the abort before any delete; every row must have
/// been cleared by its own successful backend reply.
/// A retry while already `aborting` is idempotent; it names the same attempt
/// and never reopens staging.
pub(crate) async fn begin_abort(
    pool: &SqlitePool,
    app_id: &str,
    generation: &str,
    operation_key: &str,
    claim_token: &str,
    abort_token: &str,
) -> sqlx::Result<AbortOutcome> {
    let mut tx = crate::authority::begin_immediate(pool).await?;
    let row: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT phase, generation, operation_key, claim_token \
         FROM project_write_embargo WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((phase, row_generation, row_operation, row_claim)) = row else {
        tx.rollback().await?;
        return Ok(AbortOutcome::Missing);
    };
    if row_generation != generation
        || row_operation != operation_key
        || row_claim.as_deref() != Some(claim_token)
    {
        tx.rollback().await?;
        return Ok(AbortOutcome::Refused);
    }
    // An armed effect is an unknown remote outcome. No phase — a first abort
    // or a retry in `aborting` — may move toward deletion while one exists,
    // including the caller's own effect row. A stale token, a prior list or a
    // row absence is never substituted for the backend's acknowledgement.
    let unsettled: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM project_data_intent WHERE app_id = ?")
            .bind(app_id)
            .fetch_one(&mut *tx)
            .await?;
    if unsettled > 0 {
        tx.rollback().await?;
        return Ok(AbortOutcome::Unsettled(unsettled));
    }
    let now = crate::models::now_iso();
    if phase == "aborting" {
        // A retry of this exact abort. The claim row must already be closed
        // `failed` under this token, or be closed here in the same immediate
        // transaction; a missing/different row is not write authority.
        let closed = sqlx::query(
            "UPDATE transfer_import SET status = 'failed', finished_at = ? \
             WHERE project_id = ? AND operation_key = ? AND status = 'running' \
             AND started_at = ?",
        )
        .bind(&now)
        .bind(app_id)
        .bind(operation_key)
        .bind(claim_token)
        .execute(&mut *tx)
        .await?;
        if closed.rows_affected() == 0 {
            let claim: Option<(String, String)> = sqlx::query_as(
                "SELECT status, started_at FROM transfer_import \
                 WHERE project_id = ? AND operation_key = ?",
            )
            .bind(app_id)
            .bind(operation_key)
            .fetch_optional(&mut *tx)
            .await?;
            if !matches!(&claim, Some((status, token)) if status == "failed" && token == claim_token)
            {
                tx.rollback().await?;
                return Ok(AbortOutcome::Refused);
            }
        }
        let row = sqlx::query_as::<_, Row>(SELECT)
            .bind(app_id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(AbortOutcome::Aborting(row));
    }
    if phase != "staging" {
        tx.rollback().await?;
        return Ok(AbortOutcome::Refused);
    }
    // First abort: the phase CAS and running -> failed share this immediate
    // transaction. A claim row that is not the exact running token refuses
    // before any phase move.
    let closed = sqlx::query(
        "UPDATE transfer_import SET status = 'failed', finished_at = ? \
         WHERE project_id = ? AND operation_key = ? AND status = 'running' \
         AND started_at = ?",
    )
    .bind(&now)
    .bind(app_id)
    .bind(operation_key)
    .bind(claim_token)
    .execute(&mut *tx)
    .await?;
    if closed.rows_affected() != 1 {
        // The scratch owner may already have closed this exact attempt. A
        // failed row under this token is closed authority, not absence; any
        // other status/token refuses before the phase CAS.
        let claim: Option<(String, String)> = sqlx::query_as(
            "SELECT status, started_at FROM transfer_import \
             WHERE project_id = ? AND operation_key = ?",
        )
        .bind(app_id)
        .bind(operation_key)
        .fetch_optional(&mut *tx)
        .await?;
        if !matches!(&claim, Some((status, token)) if status == "failed" && token == claim_token) {
            tx.rollback().await?;
            return Ok(AbortOutcome::Refused);
        }
    }
    let row = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(format!(
        "UPDATE project_write_embargo SET phase = 'aborting', abort_token = ?, updated_at = ? \
         WHERE app_id = ? AND generation = ? AND operation_key = ? \
         AND phase = 'staging' AND claim_token = ? \
         AND prepared_at IS NULL AND released_at IS NULL \
         {RETURNING}"
    )))
    .bind(abort_token)
    .bind(&now)
    .bind(app_id)
    .bind(generation)
    .bind(operation_key)
    .bind(claim_token)
    .fetch_optional(&mut *tx)
    .await?;
    match row {
        Some(row) => {
            tx.commit().await?;
            Ok(AbortOutcome::Aborting(row))
        }
        None => {
            tx.rollback().await?;
            Ok(AbortOutcome::Refused)
        }
    }
}

/// Reset a staging attempt only on the exact pre-effect path.
///
/// The caller's admission path (no `install` launch, or a pre-install check
/// before the first arm) is what proves nothing was launched; the zero-intent
/// guard here is a consistency check, not that proof. The phase CAS and the
/// claim-row deletion share one immediate transaction and both must match the
/// exact generation/operation/claim. If the claim row is already gone, the
/// reset refuses instead of silently leaving the phase moved.
pub(crate) async fn reset_staging_without_intent(
    pool: &SqlitePool,
    app_id: &str,
    generation: &str,
    operation_key: &str,
    claim_token: &str,
) -> sqlx::Result<bool> {
    let mut tx = crate::authority::begin_immediate(pool).await?;
    let now = crate::models::now_iso();
    let reset = sqlx::query(
        "UPDATE project_write_embargo SET phase = 'quarantine', claim_token = NULL, \
         abort_token = NULL, updated_at = ? \
         WHERE app_id = ? AND generation = ? AND operation_key = ? \
         AND phase = 'staging' AND claim_token = ? \
         AND NOT EXISTS (SELECT 1 FROM project_data_intent WHERE app_id = ?)",
    )
    .bind(&now)
    .bind(app_id)
    .bind(generation)
    .bind(operation_key)
    .bind(claim_token)
    .bind(app_id)
    .execute(&mut *tx)
    .await?;
    if reset.rows_affected() != 1 {
        tx.rollback().await?;
        return Ok(false);
    }
    let claimed = sqlx::query(
        "DELETE FROM transfer_import WHERE project_id = ? AND operation_key = ? \
         AND status = 'running' AND started_at = ?",
    )
    .bind(app_id)
    .bind(operation_key)
    .bind(claim_token)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() != 1 {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

/// Whether a certified source quiesce may be requested for reverse. A
/// destination that is still `quarantine`/`staging`/`staged`/`aborting` is
/// scratch, not a consistent source; `preparing` and `released` are eligible.
/// No row means an ordinary project with no embargo.
pub(crate) async fn reverse_ineligible(
    pool: &SqlitePool,
    app_id: &str,
) -> sqlx::Result<Option<String>> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    match row {
        None => Ok(None),
        Some((phase,)) if phase == "preparing" || phase == "released" => Ok(None),
        Some((phase,)) => Ok(Some(phase)),
    }
}

/// Close a successful import inside the completion transaction. The exact
/// operation/claim are the CAS; if either is stale the metadata commit rolls
/// back with it.
pub(crate) async fn mark_staged_tx(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    app_id: &str,
    generation: &str,
    operation_key: &str,
    claim_token: &str,
    staged_sha: &str,
    receipt_sha256: &str,
) -> sqlx::Result<bool> {
    let now = crate::models::now_iso();
    let done = sqlx::query(
        "UPDATE project_write_embargo SET phase = 'staged', staged_at = ?, \
         staged_sha = ?, staged_receipt_sha256 = ?, updated_at = ? \
         WHERE app_id = ? AND generation = ? AND operation_key = ? \
         AND phase = 'staging' AND claim_token = ?",
    )
    .bind(&now)
    .bind(staged_sha)
    .bind(receipt_sha256)
    .bind(&now)
    .bind(app_id)
    .bind(generation)
    .bind(operation_key)
    .bind(claim_token)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Finish the deletion only after the caller proved the staged copy empty and
/// settled every effect row.
///
/// The abort itself is the phase authorization; the zero-intent guard is the
/// proof. A retry after an already-committed finish is idempotent, but a row
/// still carrying any effect or any other phase is never reported settled.
pub(crate) async fn finish_abort(
    pool: &SqlitePool,
    app_id: &str,
    generation: &str,
    operation_key: &str,
    claim_token: &str,
    abort_token: &str,
) -> sqlx::Result<bool> {
    let now = crate::models::now_iso();
    let done = sqlx::query(
        "UPDATE project_write_embargo SET phase = 'aborted', aborted_at = ?, updated_at = ? \
         WHERE app_id = ? AND generation = ? AND operation_key = ? \
         AND phase = 'aborting' AND claim_token = ? AND abort_token = ? \
         AND NOT EXISTS (SELECT 1 FROM project_data_intent WHERE project_data_intent.app_id = ?)",
    )
    .bind(&now)
    .bind(&now)
    .bind(app_id)
    .bind(generation)
    .bind(operation_key)
    .bind(claim_token)
    .bind(abort_token)
    .bind(app_id)
    .execute(pool)
    .await?;
    if done.rows_affected() == 1 {
        return Ok(true);
    }
    let aborted: Option<(String,)> = sqlx::query_as(
        "SELECT phase FROM project_write_embargo \
         WHERE app_id = ? AND generation = ? AND operation_key = ? \
         AND phase = 'aborted' AND claim_token = ? AND abort_token = ?",
    )
    .bind(app_id)
    .bind(generation)
    .bind(operation_key)
    .bind(claim_token)
    .bind(abort_token)
    .fetch_optional(pool)
    .await?;
    Ok(aborted.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-embargo");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (crate::db::connect(&url).await.expect("connect"), guard)
    }

    async fn seed_app(pool: &SqlitePool, id: &str) {
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, \
             listen_port, internal_port, desired_state, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 30000, 30001, 'running', 't', 't')",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .bind(format!("{id}.localhost"))
        .bind(format!("git/{id}"))
        .bind(format!("s3://noite/fleets/{id}"))
        .execute(pool)
        .await
        .expect("seed app");
    }

    async fn seed_claim(pool: &SqlitePool, app_id: &str, key: &str, token: &str) {
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES (?, ?, 'test', 'h', 'running', NULL, ?, NULL) \
             ON CONFLICT (project_id, operation_key) DO UPDATE SET \
             status = 'running', started_at = excluded.started_at, finished_at = NULL, receipt = NULL",
        )
        .bind(app_id)
        .bind(key)
        .bind(token)
        .execute(pool)
        .await
        .expect("seed claim");
    }

    async fn seed_embargo(pool: &SqlitePool, app_id: &str, phase: &str) {
        sqlx::query(
            "INSERT INTO project_write_embargo \
             (app_id, kind, generation, operation_key, phase, created_at, updated_at) \
             VALUES (?, 'transfer_destination', 'gen-1', 'op-1', ?, 't', 't')",
        )
        .bind(app_id)
        .bind(phase)
        .execute(pool)
        .await
        .expect("seed embargo");
    }

    #[tokio::test]
    async fn every_blocking_phase_refuses_and_released_opens() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        for phase in [
            "quarantine",
            "staging",
            "staged",
            "preparing",
            "aborting",
            "aborted",
        ] {
            sqlx::query("DELETE FROM project_write_embargo WHERE app_id = ?")
                .bind("destination")
                .execute(&pool)
                .await
                .expect("reset");
            seed_embargo(&pool, "destination", phase).await;
            let row = active(&pool, "destination")
                .await
                .expect("read")
                .expect("blocking row");
            assert_eq!(row.phase, phase);
            assert_eq!(row.generation, "gen-1");
        }
        sqlx::query("DELETE FROM project_write_embargo WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("reset");
        seed_embargo(&pool, "destination", "released").await;
        assert!(active(&pool, "destination").await.expect("read").is_none());
    }

    #[tokio::test]
    async fn a_malformed_phase_fails_closed() {
        // The table CHECK prevents this shape in production; the read helper
        // must still treat any non-`released` value as a live hold.
        let row = Row {
            kind: "transfer_destination".into(),
            operation_key: "op-1".into(),
            generation: "gen-1".into(),
            phase: "bogus".into(),
            claim_token: None,
            abort_token: None,
        };
        assert!(row.blocks_writers());
        let (pool, _guard) = pool().await;
        assert!(active(&pool, "missing").await.expect("read").is_none());
    }

    #[tokio::test]
    async fn guarded_settings_write_refuses_a_destination_until_released() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staging").await;
        match crate::db::fence::begin_write(&pool, "destination").await {
            Err(crate::db::fence::WriteRefusal::Embargoed(row)) => {
                assert_eq!(row.phase, "staging");
            }
            other => panic!("a destination must refuse the guarded write: {other:?}"),
        }
        sqlx::query("UPDATE project_write_embargo SET phase = 'released' WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("release");
        assert!(
            crate::db::fence::begin_write(&pool, "destination")
                .await
                .is_ok(),
            "released opens the guarded write"
        );
    }
    #[tokio::test]
    async fn create_commits_the_destination_embargo_with_the_app_row() {
        let (pool, _guard) = pool().await;
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app_with_pending_and_state(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "Destination",
                slug: "destination",
                user_id: "local",
                subdomain: "destination.localhost",
                listen: 30_100,
                internal: 30_101,
            },
            Some(&crate::db::NewCreatePending {
                idem_key: "destination-key",
                principal_id: "test",
                body_hash: "hash",
            }),
            Some("held"),
            Some(&crate::db::NewWriteEmbargo {
                kind: "transfer_destination",
                operation_key: "op-1",
                generation: "gen-1",
            }),
        )
        .await
        .expect("create destination");
        assert_eq!(app.desired_state, crate::models::DesiredState::Stopped);
        assert_eq!(
            crate::db::get_project_state(&pool, &app.id)
                .await
                .expect("state"),
            "held"
        );
        let row = active(&pool, &app.id)
            .await
            .expect("read")
            .expect("embargo row");
        assert_eq!(row.phase, "quarantine");
        assert_eq!(row.generation, "gen-1");

        // A second create under the same pending key fails inside the same
        // transaction and leaves neither an app nor an embargo behind.
        let failed = crate::db::create_app_with_pending_and_state(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "Destination Two",
                slug: "destination-two",
                user_id: "local",
                subdomain: "destination-two.localhost",
                listen: 30_102,
                internal: 30_103,
            },
            Some(&crate::db::NewCreatePending {
                idem_key: "destination-key",
                principal_id: "test",
                body_hash: "hash",
            }),
            Some("held"),
            Some(&crate::db::NewWriteEmbargo {
                kind: "transfer_destination",
                operation_key: "op-2",
                generation: "gen-2",
            }),
        )
        .await;
        assert!(failed.is_err(), "duplicate pending key must roll back");
        let apps: i64 = sqlx::query_scalar("SELECT count(*) FROM app WHERE slug = ?")
            .bind("destination-two")
            .fetch_one(&pool)
            .await
            .expect("app count");
        assert_eq!(apps, 0);
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_write_embargo WHERE generation = ?")
                .bind("gen-2")
                .fetch_one(&pool)
                .await
                .expect("embargo count");
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn intent_arm_refuses_an_embargoed_destination() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staging").await;
        let refusal =
            crate::db::intent::arm(&pool, "destination", crate::db::intent::Operation::Put)
                .await
                .expect_err("an embargoed destination must not arm a backend write");
        assert!(matches!(refusal, crate::db::intent::ArmError::Embargoed));
        let intents: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_data_intent WHERE app_id = ?")
                .bind("destination")
                .fetch_one(&pool)
                .await
                .expect("intent count");
        assert_eq!(intents, 0);
    }
    async fn claim_token(pool: &SqlitePool, app_id: &str, token: &str) {
        sqlx::query("UPDATE project_write_embargo SET claim_token = ? WHERE app_id = ?")
            .bind(token)
            .bind(app_id)
            .execute(pool)
            .await
            .expect("claim token");
    }

    async fn phase(pool: &SqlitePool, app_id: &str) -> String {
        sqlx::query_scalar("SELECT phase FROM project_write_embargo WHERE app_id = ?")
            .bind(app_id)
            .fetch_one(pool)
            .await
            .expect("phase")
    }

    #[tokio::test]
    async fn exact_binding_is_the_only_abort_authority() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staging").await;
        claim_token(&pool, "destination", "claim-1").await;
        seed_claim(&pool, "destination", "op-1", "claim-1").await;

        for (generation, operation, token) in [
            ("gen-wrong", "op-1", "claim-1"),
            ("gen-1", "op-2", "claim-1"),
            ("gen-1", "op-1", "claim-wrong"),
        ] {
            assert!(
                matches!(
                    begin_abort(
                        &pool,
                        "destination",
                        generation,
                        operation,
                        token,
                        "abort-1"
                    )
                    .await
                    .expect("abort"),
                    AbortOutcome::Refused
                ),
                "{generation}/{operation}/{token} must not own the abort"
            );
        }
        assert_eq!(phase(&pool, "destination").await, "staging");

        let AbortOutcome::Aborting(row) =
            begin_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-1")
                .await
                .expect("abort")
        else {
            panic!("the exact staging claim owns the abort");
        };
        assert_eq!(row.phase, "aborting");
        // A retry is idempotent only for the same exact operation/generation/
        // claim; another claim token does not own this abort.
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "op-1", "other", "abort-2")
                .await
                .expect("wrong claim retry"),
            AbortOutcome::Refused
        ));
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-2")
                .await
                .expect("retry"),
            AbortOutcome::Aborting(_)
        ));
        assert!(
            finish_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-1")
                .await
                .expect("finish")
        );
        assert_eq!(phase(&pool, "destination").await, "aborted");
        assert!(
            finish_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-1")
                .await
                .expect("finish replay"),
            "an already committed finish is idempotent"
        );

        // A staged import is a completed copy, not an abortable attempt.
        sqlx::query("DELETE FROM project_write_embargo WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("reset");
        seed_embargo(&pool, "destination", "staged").await;
        claim_token(&pool, "destination", "claim-1").await;
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-1")
                .await
                .expect("abort"),
            AbortOutcome::Refused
        ));
    }

    #[tokio::test]
    async fn abort_refuses_any_staging_effect_including_its_own() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staging").await;
        claim_token(&pool, "destination", "claim-1").await;
        seed_claim(&pool, "destination", "op-1", "claim-1").await;
        let own = crate::db::intent::arm_staging(
            &pool,
            "destination",
            "gen-1",
            "claim-1",
            "put:one",
            crate::db::intent::Operation::Put,
        )
        .await
        .expect("own effect row");
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-1")
                .await
                .expect("abort"),
            AbortOutcome::Unsettled(1)
        ));
        assert_eq!(phase(&pool, "destination").await, "staging");
        crate::db::intent::clear(&pool, &own)
            .await
            .expect("acknowledged effect settles");
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-1")
                .await
                .expect("abort"),
            AbortOutcome::Aborting(_)
        ));
        assert!(
            finish_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-1")
                .await
                .expect("finish settled")
        );

        // A row not acknowledged by this caller is equally not proof.
        sqlx::query("DELETE FROM project_write_embargo WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("reset");
        seed_embargo(&pool, "destination", "staging").await;
        claim_token(&pool, "destination", "claim-2").await;
        seed_claim(&pool, "destination", "op-1", "claim-2").await;
        sqlx::query(
            "INSERT INTO project_data_intent (intent_id, app_id, operation, armed_at) \
             VALUES ('foreign-intent', 'destination', 'put', 't')",
        )
        .execute(&pool)
        .await
        .expect("foreign effect");
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "op-1", "claim-2", "abort-1")
                .await
                .expect("abort"),
            AbortOutcome::Unsettled(1)
        ));
        assert_eq!(phase(&pool, "destination").await, "staging");
    }

    #[tokio::test]
    async fn reset_requires_no_effect_and_the_exact_claim() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staging").await;
        claim_token(&pool, "destination", "claim-1").await;
        sqlx::query(
            "INSERT INTO transfer_import \
             (project_id, operation_key, principal_id, body_hash, status, receipt, started_at, finished_at) \
             VALUES ('destination', 'op-1', 'test', 'h', 'running', NULL, 'claim-1', NULL)",
        )
        .execute(&pool)
        .await
        .expect("claim row");

        let own = crate::db::intent::arm_staging(
            &pool,
            "destination",
            "gen-1",
            "claim-1",
            "put:one",
            crate::db::intent::Operation::Put,
        )
        .await
        .expect("own effect row");
        assert!(
            !reset_staging_without_intent(&pool, "destination", "gen-1", "op-1", "claim-1")
                .await
                .expect("reset"),
            "an armed effect forbids the reset"
        );
        crate::db::intent::clear(&pool, &own)
            .await
            .expect("acknowledged effect settles");
        assert!(
            !reset_staging_without_intent(&pool, "destination", "gen-1", "op-1", "wrong")
                .await
                .expect("wrong token"),
            "only the exact claim resets"
        );
        assert!(
            reset_staging_without_intent(&pool, "destination", "gen-1", "op-1", "claim-1")
                .await
                .expect("reset")
        );
        let row = get(&pool, "destination").await.expect("read").expect("row");
        assert_eq!(row.phase, "quarantine");
        assert_eq!(row.claim_token, None);
        let claims: i64 =
            sqlx::query_scalar("SELECT count(*) FROM transfer_import WHERE project_id = ?")
                .bind("destination")
                .fetch_one(&pool)
                .await
                .expect("claims");
        assert_eq!(claims, 0, "the reset leaves the key unused");
    }

    #[tokio::test]
    async fn a_staged_copy_requires_its_exact_sha_to_prepare() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staged").await;
        sqlx::query(
            "UPDATE project_write_embargo SET staged_sha = 'sha-1', claim_token = 'claim-1' \
             WHERE app_id = ?",
        )
        .bind("destination")
        .execute(&pool)
        .await
        .expect("staged sha");
        assert!(begin_prepare(&pool, "destination", "gen-1", "wrong-sha")
            .await
            .expect("prepare")
            .is_none());
        let prepared = begin_prepare(&pool, "destination", "gen-1", "sha-1")
            .await
            .expect("prepare")
            .expect("preparing");
        assert_eq!(prepared.phase, "preparing");
        seed_claim(&pool, "destination", "op-1", "claim-1").await;
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-1")
                .await
                .expect("abort"),
            AbortOutcome::Refused
        ));
    }
    #[tokio::test]
    async fn reverse_eligible_can_fence_a_prepared_or_released_destination() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        for (phase, fence_id) in [
            ("preparing", "fence-prepared"),
            ("released", "fence-released"),
        ] {
            sqlx::query("DELETE FROM project_fence WHERE app_id = ?")
                .bind("destination")
                .execute(&pool)
                .await
                .expect("reset fence");
            sqlx::query("DELETE FROM project_write_embargo WHERE app_id = ?")
                .bind("destination")
                .execute(&pool)
                .await
                .expect("reset embargo");
            seed_embargo(&pool, "destination", phase).await;
            assert!(
                reverse_ineligible(&pool, "destination")
                    .await
                    .expect("eligibility")
                    .is_none(),
                "a {phase} destination may request a source quiesce for reverse"
            );
            assert!(
                matches!(
                    crate::db::fence::begin(&pool, "destination", fence_id, fence_id, "test")
                        .await
                        .expect("begin fence"),
                    crate::db::fence::BeginFence::Started(_)
                ),
                "a {phase} destination may start a fence; this is not a Preserve receipt"
            );
            assert!(
                crate::service::fence::require_writable(&pool, "destination")
                    .await
                    .is_err(),
                "a live fence, not held, refuses writers during reverse"
            );
        }
    }
    #[tokio::test]
    async fn only_prepared_or_released_destinations_are_reverse_eligible() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        for phase in ["quarantine", "staging", "staged", "aborting", "aborted"] {
            sqlx::query("DELETE FROM project_write_embargo WHERE app_id = ?")
                .bind("destination")
                .execute(&pool)
                .await
                .expect("reset");
            seed_embargo(&pool, "destination", phase).await;
            assert_eq!(
                reverse_ineligible(&pool, "destination")
                    .await
                    .expect("eligibility"),
                Some(phase.to_string()),
                "{phase} is scratch, not a reverse source"
            );
        }
        for phase in ["preparing", "released"] {
            sqlx::query("DELETE FROM project_write_embargo WHERE app_id = ?")
                .bind("destination")
                .execute(&pool)
                .await
                .expect("reset");
            seed_embargo(&pool, "destination", phase).await;
            assert_eq!(
                reverse_ineligible(&pool, "destination")
                    .await
                    .expect("eligibility"),
                None,
                "{phase} may request a certified source quiesce"
            );
        }
        sqlx::query("DELETE FROM project_write_embargo WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("reset");
        assert_eq!(
            reverse_ineligible(&pool, "destination")
                .await
                .expect("eligibility"),
            None,
            "an ordinary project has no embargo eligibility gate"
        );
    }
    #[tokio::test]
    async fn staging_effects_require_the_exact_claim_and_clear_one_by_one() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staging").await;
        claim_token(&pool, "destination", "claim-1").await;

        assert!(matches!(
            crate::db::intent::arm_staging(
                &pool,
                "destination",
                "gen-1",
                "wrong-claim",
                "put:one",
                crate::db::intent::Operation::Put,
            )
            .await,
            Err(crate::db::intent::ArmError::ClaimLost)
        ));
        let first = crate::db::intent::arm_staging(
            &pool,
            "destination",
            "gen-1",
            "claim-1",
            "put:one",
            crate::db::intent::Operation::Put,
        )
        .await
        .expect("exact claim arms");
        // Re-arming the same effect is idempotent; a second effect is its
        // own independently counted row.
        crate::db::intent::arm_staging(
            &pool,
            "destination",
            "gen-1",
            "claim-1",
            "put:one",
            crate::db::intent::Operation::Put,
        )
        .await
        .expect("re-arm is idempotent");
        let second = crate::db::intent::arm_staging(
            &pool,
            "destination",
            "gen-1",
            "claim-1",
            "put:two",
            crate::db::intent::Operation::Put,
        )
        .await
        .expect("second effect");
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_data_intent WHERE app_id = ?")
                .bind("destination")
                .fetch_one(&pool)
                .await
                .expect("intent count");
        assert_eq!(count, 2);
        crate::db::intent::clear(&pool, &first)
            .await
            .expect("first ack");
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_data_intent WHERE app_id = ?")
                .bind("destination")
                .fetch_one(&pool)
                .await
                .expect("intent count");
        assert_eq!(count, 1, "one acknowledged effect never clears another");
        crate::db::intent::clear(&pool, &second)
            .await
            .expect("second ack");
        // A newer install/abort no longer matches: the next effect refuses.
        sqlx::query("UPDATE project_write_embargo SET phase = 'aborting' WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("abort wins");
        assert!(matches!(
            crate::db::intent::arm_staging(
                &pool,
                "destination",
                "gen-1",
                "claim-1",
                "put:three",
                crate::db::intent::Operation::Put,
            )
            .await,
            Err(crate::db::intent::ArmError::ClaimLost)
        ));
    }

    #[tokio::test]
    async fn finish_and_reset_require_the_exact_identity() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staging").await;
        claim_token(&pool, "destination", "claim-1").await;
        seed_claim(&pool, "destination", "op-1", "claim-1").await;
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-1")
                .await
                .expect("abort"),
            AbortOutcome::Aborting(_)
        ));
        assert!(
            !finish_abort(&pool, "destination", "gen-1", "op-2", "claim-1", "abort-1")
                .await
                .expect("wrong op"),
            "another operation cannot finish this abort"
        );
        assert!(
            !finish_abort(&pool, "destination", "gen-1", "op-1", "claim-2", "abort-1")
                .await
                .expect("wrong claim"),
            "another claim cannot finish this abort"
        );
        assert!(
            !finish_abort(
                &pool,
                "destination",
                "gen-1",
                "op-1",
                "claim-1",
                "abort-other"
            )
            .await
            .expect("wrong abort token"),
            "the stored abort token is the CAS"
        );
        assert!(
            finish_abort(&pool, "destination", "gen-1", "op-1", "claim-1", "abort-1")
                .await
                .expect("exact finish")
        );

        sqlx::query("DELETE FROM project_write_embargo WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("reset");
        seed_embargo(&pool, "destination", "staging").await;
        claim_token(&pool, "destination", "claim-1").await;
        seed_claim(&pool, "destination", "op-1", "claim-1").await;
        assert!(
            !reset_staging_without_intent(&pool, "destination", "gen-wrong", "op-1", "claim-1")
                .await
                .expect("wrong generation"),
            "the generation is part of the reset CAS"
        );
        assert_eq!(phase(&pool, "destination").await, "staging");
        sqlx::query("DELETE FROM transfer_import WHERE project_id = 'destination'")
            .execute(&pool)
            .await
            .expect("missing claim");
        assert!(
            !reset_staging_without_intent(&pool, "destination", "gen-1", "op-1", "claim-1")
                .await
                .expect("missing claim"),
            "a reset with no running claim row is refused"
        );
        assert_eq!(phase(&pool, "destination").await, "staging");
    }

    #[tokio::test]
    async fn a_live_fence_wins_over_an_embargo_for_writers() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staging").await;
        assert!(matches!(
            crate::db::fence::begin(&pool, "destination", "fence-1", "fence-key", "test")
                .await
                .expect("begin fence"),
            crate::db::fence::BeginFence::Started(_)
        ));
        match crate::db::fence::begin_write(&pool, "destination").await {
            Err(crate::db::fence::WriteRefusal::Fenced(_)) => {}
            other => panic!("a live fence must win over the embargo: {other:?}"),
        }
        assert!(
            crate::service::fence::require_writable(&pool, "destination")
                .await
                .is_err()
        );
    }
}
