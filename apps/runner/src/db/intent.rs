//! Durable per-project R2 mutation intents (stack spec §7 phase 4).
//!
//! The in-memory [`crate::service::mutation_gate`] proves that the runner's own
//! backend call finished before certification. It cannot survive a runner
//! restart, and it cannot tell a lost acknowledgement from a write that never
//! reached the store. This table is the restart-durable half: one **create-only**
//! row is armed in the same transaction that re-reads the fence and the project
//! row, immediately before `cello r2 put|delete` launches, and it is deleted
//! only on a definitive positive acknowledgement.
//!
//! A row stores no key, bucket, body or credential: an operator-safe count is
//! all quiesce needs. Leaving a row after an uncertain child is deliberate —
//! a timeout, a killed process, a non-zero exit, a restart or a credential
//! expiry cannot exclude an already accepted remote write. Nothing (no time
//! delay, list/HEAD read, process death or resume) clears an ambiguous row.
//!
//! Ordering: [`arm`] and [`crate::db::fence::begin`] both use one
//! `BEGIN IMMEDIATE` transaction. Whichever commits first orders the other:
//! a hold committed before the arm makes it refuse without spawning the child,
//! and an arm committed first is visible to quiesce's guarded certification.
//! No transaction is held across the remote call.

use std::fmt;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::models::now_iso;

/// The two R2 backend verbs a runner can launch against tenant data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Put,
    Delete,
}

impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Put => "put",
            Self::Delete => "delete",
        }
    }
}

/// Why a backend write was refused before it could launch.
#[derive(Debug)]
pub enum ArmError {
    /// The project row vanished between the caller's lookup and this
    /// transaction; nothing was armed and nothing is sent.
    ProjectGone,
    /// A live migration fence published while the request was admitted. The
    /// child is never spawned.
    Quiesced,
    /// A transfer destination embargo holds the project; the child is never
    /// spawned.
    Embargoed,
    /// The staging claim token/generation no longer owns this destination;
    /// a newer install or an abort owns it now.
    ClaimLost,
    /// The intent row could not be written; fail closed rather than launch an
    /// unrecorded mutation.
    Unavailable(sqlx::Error),
}

impl fmt::Display for ArmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProjectGone => f.write_str("project not found"),
            Self::Quiesced => {
                f.write_str("project is quiesced for migration; resume it before writing")
            }
            Self::Embargoed => {
                f.write_str("project is a transfer destination; release it before writing")
            }
            Self::ClaimLost => f.write_str("the staging claim no longer owns this destination"),
            Self::Unavailable(_) => f.write_str("project data intent state is unavailable"),
        }
    }
}

impl std::error::Error for ArmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unavailable(error) => Some(error),
            Self::ProjectGone | Self::Quiesced | Self::Embargoed | Self::ClaimLost => None,
        }
    }
}

/// One armed backend write. The caller clears exactly this row on a positive
/// acknowledgement; dropping the value does not clear anything.
#[derive(Debug, Clone)]
pub struct Intent {
    app_id: String,
    intent_id: String,
}

impl Intent {
    /// The project this intent belongs to (safe to log; never a key).
    pub fn app_id(&self) -> &str {
        &self.app_id
    }
}

/// Arm one backend write under the project's durable fence ordering.
///
/// One immediate transaction checks that the project still exists and that no
/// live fence holds it, then inserts the intent. A fence row that exists and
/// is anything other than `resumed` refuses (a malformed state fails closed).
/// The caller launches the child only after this returns.
pub async fn arm(
    pool: &SqlitePool,
    app_id: &str,
    operation: Operation,
) -> Result<Intent, ArmError> {
    let mut tx = crate::authority::begin_immediate(pool)
        .await
        .map_err(ArmError::Unavailable)?;
    let exists: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM app WHERE id = ?")
        .bind(app_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(ArmError::Unavailable)?;
    if exists.is_none() {
        tx.rollback().await.map_err(ArmError::Unavailable)?;
        return Err(ArmError::ProjectGone);
    }
    let fence: Option<(String,)> =
        sqlx::query_as("SELECT state FROM project_fence WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(ArmError::Unavailable)?;
    if let Some((state,)) = fence {
        if state != "resumed" {
            tx.rollback().await.map_err(ArmError::Unavailable)?;
            return Err(ArmError::Quiesced);
        }
    }
    if crate::db::embargo::blocking(&mut *tx, app_id)
        .await
        .map_err(ArmError::Unavailable)?
        .is_some()
    {
        tx.rollback().await.map_err(ArmError::Unavailable)?;
        return Err(ArmError::Embargoed);
    }
    let intent_id = crate::models::new_id();
    let armed_at = now_iso();
    sqlx::query(
        "INSERT INTO project_data_intent (intent_id, app_id, operation, armed_at) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(&intent_id)
    .bind(app_id)
    .bind(operation.as_str())
    .bind(&armed_at)
    .execute(&mut *tx)
    .await
    .map_err(ArmError::Unavailable)?;
    tx.commit().await.map_err(ArmError::Unavailable)?;
    Ok(Intent {
        app_id: app_id.to_string(),
        intent_id,
    })
}

/// The deterministic row id of one staging effect.
///
/// It binds the exact destination, guard generation, operation key, claim
/// token and effect (destination object key, Git effect, or cleanup step).
/// Arming is therefore idempotent for that one effect, and a row can only be
/// cleared by the caller that holds its `Intent` after the backend replied.
pub(crate) fn staging_intent_id(
    app_id: &str,
    generation: &str,
    operation_key: &str,
    claim_token: &str,
    effect: &str,
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"noite-staging-intent\0");
    digest.update(app_id.as_bytes());
    digest.update(b"\0");
    digest.update(generation.as_bytes());
    digest.update(b"\0");
    digest.update(operation_key.as_bytes());
    digest.update(b"\0");
    digest.update(claim_token.as_bytes());
    digest.update(b"\0");
    digest.update(effect.as_bytes());
    format!(
        "staging-{}",
        crate::replay_scenario::hex_digest(digest.finalize().as_slice())
    )
}

/// Arm one staging effect owned by an exact staging claim.
///
/// Same `BEGIN IMMEDIATE` protocol as [`arm`], but the authority is the
/// embargo row itself: the project must still be `staging` at the caller's
/// generation and claim token, and no live fence may hold it. `effect` names
/// the one destination mutation about to launch (hashed into the row id), so
/// effects are counted independently. The returned intent stays armed until
/// the caller observes that exact backend call's successful reply; a lost
/// response, timeout, restart or expiry can never clear it.
pub(crate) async fn arm_staging(
    pool: &SqlitePool,
    app_id: &str,
    generation: &str,
    claim_token: &str,
    effect: &str,
    operation: Operation,
) -> Result<Intent, ArmError> {
    let mut tx = crate::authority::begin_immediate(pool)
        .await
        .map_err(ArmError::Unavailable)?;
    let exists: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM app WHERE id = ?")
        .bind(app_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(ArmError::Unavailable)?;
    if exists.is_none() {
        tx.rollback().await.map_err(ArmError::Unavailable)?;
        return Err(ArmError::ProjectGone);
    }
    let fence: Option<(String,)> =
        sqlx::query_as("SELECT state FROM project_fence WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(ArmError::Unavailable)?;
    if let Some((state,)) = fence {
        if state != "resumed" {
            tx.rollback().await.map_err(ArmError::Unavailable)?;
            return Err(ArmError::Quiesced);
        }
    }
    let owner: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT phase, generation, operation_key, claim_token \
         FROM project_write_embargo WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ArmError::Unavailable)?;
    let operation_key = match owner {
        Some((phase, row_generation, operation_key, Some(row_claim)))
            if phase == "staging" && row_generation == generation && row_claim == claim_token =>
        {
            operation_key
        }
        _ => {
            tx.rollback().await.map_err(ArmError::Unavailable)?;
            return Err(ArmError::ClaimLost);
        }
    };
    let intent_id = staging_intent_id(app_id, generation, &operation_key, claim_token, effect);
    let armed_at = now_iso();
    sqlx::query(
        "INSERT INTO project_data_intent (intent_id, app_id, operation, armed_at) \
         VALUES (?, ?, ?, ?) ON CONFLICT (intent_id) DO NOTHING",
    )
    .bind(&intent_id)
    .bind(app_id)
    .bind(operation.as_str())
    .bind(&armed_at)
    .execute(&mut *tx)
    .await
    .map_err(ArmError::Unavailable)?;
    tx.commit().await.map_err(ArmError::Unavailable)?;
    Ok(Intent {
        app_id: app_id.to_string(),
        intent_id,
    })
}

/// Arm one cleanup effect owned by the exact abort.
///
/// Cleanup starts only after `begin_abort` moved the destination to
/// `aborting` and proved no effect was armed. The authority this time is the
/// stored abort token plus the generation and claim token, so a live import's
/// `arm_staging` (which still requires `staging`) cannot add a write while
/// the abort clears. The row is cleared only by the delete call's successful
/// reply.
pub(crate) async fn arm_cleanup(
    pool: &SqlitePool,
    app_id: &str,
    generation: &str,
    claim_token: &str,
    abort_token: &str,
    effect: &str,
    operation: Operation,
) -> Result<Intent, ArmError> {
    let mut tx = crate::authority::begin_immediate(pool)
        .await
        .map_err(ArmError::Unavailable)?;
    let fence: Option<(String,)> =
        sqlx::query_as("SELECT state FROM project_fence WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(ArmError::Unavailable)?;
    if let Some((state,)) = fence {
        if state != "resumed" {
            tx.rollback().await.map_err(ArmError::Unavailable)?;
            return Err(ArmError::Quiesced);
        }
    }
    type OwnerRow = (String, String, String, Option<String>, Option<String>);
    let owner: Option<OwnerRow> = sqlx::query_as(
        "SELECT phase, generation, operation_key, claim_token, abort_token \
         FROM project_write_embargo WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ArmError::Unavailable)?;
    let operation_key = match owner {
        Some((phase, row_generation, operation_key, Some(row_claim), Some(row_abort)))
            if phase == "aborting"
                && row_generation == generation
                && row_claim == claim_token
                && row_abort == abort_token =>
        {
            operation_key
        }
        _ => {
            tx.rollback().await.map_err(ArmError::Unavailable)?;
            return Err(ArmError::ClaimLost);
        }
    };
    let intent_id = staging_intent_id(app_id, generation, &operation_key, claim_token, effect);
    let armed_at = now_iso();
    sqlx::query(
        "INSERT INTO project_data_intent (intent_id, app_id, operation, armed_at) \
         VALUES (?, ?, ?, ?) ON CONFLICT (intent_id) DO NOTHING",
    )
    .bind(&intent_id)
    .bind(app_id)
    .bind(operation.as_str())
    .bind(&armed_at)
    .execute(&mut *tx)
    .await
    .map_err(ArmError::Unavailable)?;
    tx.commit().await.map_err(ArmError::Unavailable)?;
    Ok(Intent {
        app_id: app_id.to_string(),
        intent_id,
    })
}

/// Clear exactly the caller's own row after a definitive backend success.
///
/// An error here is reported to the caller but never retried implicitly: the
/// row stays armed, so a later quiesce conservatively answers pending rather
/// than claiming no mutation is outstanding.
pub async fn clear(pool: &SqlitePool, intent: &Intent) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM project_data_intent WHERE intent_id = ? AND app_id = ?")
        .bind(&intent.intent_id)
        .bind(&intent.app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// How many backend writes for this project still have an unsettled outcome.
pub async fn unsettled(pool: &SqlitePool, app_id: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM project_data_intent WHERE app_id = ?")
        .bind(app_id)
        .fetch_one(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::fence;

    async fn pool_with_app() -> sqlx::SqlitePool {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app-intent', 'intent', 'intent', 'intent.localhost', 'git/intent', 's3://noite/fleets/intent', 't', 't')",
        )
        .execute(&pool)
        .await
        .expect("app row");
        pool
    }

    #[tokio::test]
    async fn arm_clears_and_counts_only_its_own_project() {
        let pool = pool_with_app().await;
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app-other', 'other', 'other', 'other.localhost', 'git/other', 's3://noite/fleets/other', 't', 't')",
        )
        .execute(&pool)
        .await
        .expect("other app row");
        let first = arm(&pool, "app-intent", Operation::Put).await.expect("arm");
        let other = arm(&pool, "app-other", Operation::Delete)
            .await
            .expect("other arm");
        assert_eq!(unsettled(&pool, "app-intent").await.expect("count"), 1);
        clear(&pool, &first).await.expect("clear first");
        assert_eq!(unsettled(&pool, "app-intent").await.expect("count"), 0);
        assert_eq!(unsettled(&pool, "app-other").await.expect("count"), 1);
        clear(&pool, &other).await.expect("clear other");
        assert_eq!(unsettled(&pool, "app-other").await.expect("count"), 0);
        pool.close().await;
    }

    #[tokio::test]
    async fn a_committed_hold_refuses_before_arming() {
        let pool = pool_with_app().await;
        fence::begin(&pool, "app-intent", "f1", "key", "principal")
            .await
            .expect("fence row");
        let error = arm(&pool, "app-intent", Operation::Put)
            .await
            .expect_err("a live fence refuses the arm");
        assert!(matches!(error, ArmError::Quiesced), "{error:?}");
        assert_eq!(unsettled(&pool, "app-intent").await.expect("count"), 0);
        pool.close().await;
    }

    #[tokio::test]
    async fn a_missing_project_refuses_before_arming() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory pool");
        let error = arm(&pool, "gone", Operation::Put)
            .await
            .expect_err("a missing project refuses the arm");
        assert!(matches!(error, ArmError::ProjectGone), "{error:?}");
        pool.close().await;
    }
}
