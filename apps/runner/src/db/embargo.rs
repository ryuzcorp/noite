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
}

impl Row {
    /// Whether this row refuses writers. Only the explicit `released` phase
    /// opens a project; a malformed value is a live hold.
    pub fn blocks_writers(&self) -> bool {
        self.phase != "released"
    }
}

const SELECT: &str = "SELECT kind, operation_key, generation, phase \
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

const RETURNING: &str = "RETURNING kind, operation_key, generation, phase";

/// Enter `staging` for one exact operation. `None` means the row is gone,
/// belongs to another generation/operation, or is in a phase that cannot
/// stage. A replay with the same claim token is idempotent.
#[allow(dead_code)] // wired by the inbound import slice
pub(crate) async fn begin_import(
    pool: &SqlitePool,
    app_id: &str,
    generation: &str,
    operation_key: &str,
    claim_token: &str,
) -> sqlx::Result<Option<Row>> {
    let now = crate::models::now_iso();
    sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(format!(
        "UPDATE project_write_embargo SET phase = 'staging', claim_token = ?, updated_at = ? \
         WHERE app_id = ? AND generation = ? AND operation_key = ? \
         AND (phase = 'quarantine' OR (phase = 'staging' AND claim_token = ?)) \
         {RETURNING}"
    )))
    .bind(claim_token)
    .bind(&now)
    .bind(app_id)
    .bind(generation)
    .bind(operation_key)
    .bind(claim_token)
    .fetch_optional(pool)
    .await
}

/// Close a successful staging install. The claim token and exact generation
/// are the CAS; a stale importer cannot mark another attempt's artifact.
#[allow(dead_code)] // wired by the inbound import slice
pub(crate) async fn mark_staged(
    pool: &SqlitePool,
    app_id: &str,
    generation: &str,
    claim_token: &str,
    staged_sha: &str,
    receipt_sha256: &str,
) -> sqlx::Result<Option<Row>> {
    let now = crate::models::now_iso();
    sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(format!(
        "UPDATE project_write_embargo SET phase = 'staged', staged_at = ?, \
         staged_sha = ?, staged_receipt_sha256 = ?, updated_at = ? \
         WHERE app_id = ? AND generation = ? AND phase = 'staging' AND claim_token = ? \
         {RETURNING}"
    )))
    .bind(&now)
    .bind(staged_sha)
    .bind(receipt_sha256)
    .bind(&now)
    .bind(app_id)
    .bind(generation)
    .bind(claim_token)
    .fetch_optional(pool)
    .await
}

/// Admit destination writes after a staged artifact. Only `staged` at the
/// exact artifact sha can become `preparing`; from here an abort is no longer
/// available and reverse is required.
#[allow(dead_code)] // wired by the inbound release slice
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

/// What a begin-abort found. `Unsettled` and `Missing` are deliberate
/// refusals, not cleanup permissions: an abort may delete only after the
/// caller has durably excluded every admitted staging effect.
#[allow(dead_code)] // wired by the inbound abort slice
#[derive(Debug)]
pub(crate) enum AbortOutcome {
    Aborting(Row),
    /// Stage PUT/git effects still have an unknown remote outcome.
    Unsettled(i64),
    /// No embargo row exists; a deleted/missing row is never proof.
    Missing,
    /// The exact generation or phase did not match.
    Refused,
}

/// Take the destination for abort. One immediate transaction closes
/// admissions (the phase CAS) and checks the durable staging effects; if any
/// `project_data_intent` remains, nothing changes and the caller must not
/// delete. A lost response or restart leaves that row in place by design.
#[allow(dead_code)] // wired by the inbound abort slice
pub(crate) async fn begin_abort(
    pool: &SqlitePool,
    app_id: &str,
    generation: &str,
    claim_token: &str,
    abort_token: &str,
) -> sqlx::Result<AbortOutcome> {
    let mut tx = crate::authority::begin_immediate(pool).await?;
    let exists: Option<(String,)> =
        sqlx::query_as("SELECT phase FROM project_write_embargo WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((phase,)) = exists else {
        tx.rollback().await?;
        return Ok(AbortOutcome::Missing);
    };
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
    let row = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(format!(
        "UPDATE project_write_embargo SET phase = 'aborting', abort_token = ?, updated_at = ? \
         WHERE app_id = ? AND generation = ? AND phase = ? AND claim_token = ? \
         AND prepared_at IS NULL AND released_at IS NULL \
         {RETURNING}"
    )))
    .bind(abort_token)
    .bind(&now)
    .bind(app_id)
    .bind(generation)
    .bind(&phase)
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

/// Whether a certified source quiesce may be requested for reverse. A
/// destination that is still `quarantine`/`staging`/`staged`/`aborting` is
/// scratch, not a consistent source; `preparing` and `released` are eligible.
/// No row means an ordinary project with no embargo.
#[allow(dead_code)] // wired by the inbound fence/reverse slice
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

/// Close a destination after the importer cleared every staged object and no
/// unsettled staging effect remains. This is the failed-import exit; the
/// operator's abandon path uses [`begin_abort`]/[`finish_abort`] instead.
pub(crate) async fn mark_aborted_after_cleanup(
    pool: &SqlitePool,
    app_id: &str,
    operation_key: &str,
    claim_token: &str,
) -> sqlx::Result<bool> {
    let now = crate::models::now_iso();
    let done = sqlx::query(
        "UPDATE project_write_embargo SET phase = 'aborted', aborted_at = ?, updated_at = ? \
         WHERE app_id = ? AND operation_key = ? AND claim_token = ? \
         AND phase IN ('staging','staged') \
         AND NOT EXISTS (SELECT 1 FROM project_data_intent WHERE project_data_intent.app_id = ?)",
    )
    .bind(&now)
    .bind(&now)
    .bind(app_id)
    .bind(operation_key)
    .bind(claim_token)
    .bind(app_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Finish the deletion only after the caller proved the staged copy empty.
#[allow(dead_code)] // wired by the inbound abort slice
pub(crate) async fn finish_abort(
    pool: &SqlitePool,
    app_id: &str,
    generation: &str,
    abort_token: &str,
) -> sqlx::Result<Option<Row>> {
    let now = crate::models::now_iso();
    sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(format!(
        "UPDATE project_write_embargo SET phase = 'aborted', aborted_at = ?, updated_at = ? \
         WHERE app_id = ? AND generation = ? AND phase = 'aborting' AND abort_token = ? \
         {RETURNING}"
    )))
    .bind(&now)
    .bind(&now)
    .bind(app_id)
    .bind(generation)
    .bind(abort_token)
    .fetch_optional(pool)
    .await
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
    #[tokio::test]
    async fn exact_generation_stages_prepares_and_aborts() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "quarantine").await;

        assert!(
            begin_import(&pool, "destination", "gen-wrong", "op-1", "claim-1")
                .await
                .expect("begin")
                .is_none()
        );
        let staging = begin_import(&pool, "destination", "gen-1", "op-1", "claim-1")
            .await
            .expect("begin")
            .expect("staging");
        assert_eq!(staging.phase, "staging");
        assert!(
            mark_staged(&pool, "destination", "gen-1", "stale", "sha", "hash")
                .await
                .expect("mark")
                .is_none()
        );
        let staged = mark_staged(&pool, "destination", "gen-1", "claim-1", "sha", "hash")
            .await
            .expect("mark")
            .expect("staged");
        assert_eq!(staged.phase, "staged");
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-wrong", "claim-1", "abort-1")
                .await
                .expect("abort"),
            AbortOutcome::Refused
        ));
        let prepared = begin_prepare(&pool, "destination", "gen-1", "sha")
            .await
            .expect("prepare")
            .expect("preparing");
        assert_eq!(prepared.phase, "preparing");
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "claim-1", "abort-1")
                .await
                .expect("abort"),
            AbortOutcome::Refused
        ));
    }

    #[tokio::test]
    async fn abort_takes_the_destination_only_before_prepare() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staged").await;
        sqlx::query("UPDATE project_write_embargo SET claim_token = 'claim-1' WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("claim token");
        let AbortOutcome::Aborting(aborting) =
            begin_abort(&pool, "destination", "gen-1", "claim-1", "abort-1")
                .await
                .expect("abort")
        else {
            panic!("a settled staged destination can abort");
        };
        assert_eq!(aborting.phase, "aborting");
        let aborted = finish_abort(&pool, "destination", "gen-1", "abort-1")
            .await
            .expect("finish")
            .expect("aborted");
        assert_eq!(aborted.phase, "aborted");
        assert!(finish_abort(&pool, "destination", "gen-1", "wrong-token")
            .await
            .expect("finish replay")
            .is_none());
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
    async fn abort_refuses_while_a_staging_effect_is_unsettled() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staged").await;
        sqlx::query("UPDATE project_write_embargo SET claim_token = 'claim-1' WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("claim token");
        sqlx::query(
            "INSERT INTO project_data_intent (intent_id, app_id, operation, armed_at) \
             VALUES ('intent-1', 'destination', 'put', 't')",
        )
        .execute(&pool)
        .await
        .expect("armed effect");
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "claim-1", "abort-1")
                .await
                .expect("abort"),
            AbortOutcome::Unsettled(1)
        ));
        assert_eq!(
            active(&pool, "destination")
                .await
                .expect("read")
                .expect("still staged")
                .phase,
            "staged",
            "an unsettled effect must not move the phase"
        );
        sqlx::query("DELETE FROM project_data_intent WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("settle");
        assert!(matches!(
            begin_abort(&pool, "destination", "gen-1", "claim-1", "abort-1")
                .await
                .expect("abort"),
            AbortOutcome::Aborting(_)
        ));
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
    async fn staging_effects_require_the_exact_claim_and_never_clear_on_retry() {
        let (pool, _guard) = pool().await;
        seed_app(&pool, "destination").await;
        seed_embargo(&pool, "destination", "staging").await;
        sqlx::query("UPDATE project_write_embargo SET claim_token = 'claim-1' WHERE app_id = ?")
            .bind("destination")
            .execute(&pool)
            .await
            .expect("claim token");

        assert!(matches!(
            crate::db::intent::arm_staging(
                &pool,
                "destination",
                "gen-1",
                "wrong-claim",
                crate::db::intent::Operation::Put,
            )
            .await,
            Err(crate::db::intent::ArmError::ClaimLost)
        ));
        let intent = crate::db::intent::arm_staging(
            &pool,
            "destination",
            "gen-1",
            "claim-1",
            crate::db::intent::Operation::Put,
        )
        .await
        .expect("exact claim arms");
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM project_data_intent WHERE app_id = ?")
                .bind("destination")
                .fetch_one(&pool)
                .await
                .expect("intent count");
        assert_eq!(count, 1);
        crate::db::intent::clear(&pool, &intent)
            .await
            .expect("settle");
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
                crate::db::intent::Operation::Put,
            )
            .await,
            Err(crate::db::intent::ArmError::ClaimLost)
        ));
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
