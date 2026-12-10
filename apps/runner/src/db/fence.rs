//! The migration fence (stack spec §7): one durable row per project that
//! makes a project's source unavailable for writes while a mover quiesces it.
//!
//! This is deliberately **not** the edge state. `held` only changes what the
//! edge serves, `desired_state='stopped'` only stops the reconcile loop from
//! spawning, and a spawn refusal only holds one process — none of them stops a
//! data writer. The fence row is the authoritative, restart-durable gate every
//! writer checks; the edge hold and the stopped intent are consequences it
//! applies atomically with the row.
//!
//! ```text
//! stateDiagram-v2
//!     [*] --> quiescing: POST …/quiesce (key K)
//!     quiescing --> quiescing: retry with K (deploy in flight, stop incomplete)
//!     quiescing --> quiesced: process exit + durability evidence
//!     quiescing --> resuming: POST …/resume (exact fence id)
//!     quiesced --> resuming: POST …/resume (exact fence id)
//!     resuming --> resumed: prior edge state + desired intent restored
//!     resumed --> quiescing: a new POST …/quiesce replaces the row (new key)
//! ```
//!
//! Only `quiescing`, `quiesced` and `resuming` block writers; `resumed` is
//! the released row kept for a replay-safe resume receipt. A new quiesce
//! overwrites the row with a fresh fence id and key, so an old fence id can
//! never unlock the new hold.

use sqlx::{Sqlite, SqlitePool};

use crate::models::now_iso;

/// The edge state a fence holds the project in while it is active. A hold is
/// a page the edge answers (`503`), never a fleet. The prior state is
/// recorded on the row and restored by resume.
pub const HOLD_STATE: &str = "held";

/// The closed fence lifecycle. Persisted as one string; parsed exhaustively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceState {
    Quiescing,
    Quiesced,
    Resuming,
    Resumed,
}

impl FenceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quiescing => "quiescing",
            Self::Quiesced => "quiesced",
            Self::Resuming => "resuming",
            Self::Resumed => "resumed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "quiescing" => Some(Self::Quiescing),
            "quiesced" => Some(Self::Quiesced),
            "resuming" => Some(Self::Resuming),
            "resumed" => Some(Self::Resumed),
            _ => None,
        }
    }

    /// Whether this fence blocks writers. `resumed` is released; everything
    /// else is a live hold.
    pub fn blocks_writers(self) -> bool {
        !matches!(self, Self::Resumed)
    }
}

/// One project's durable fence row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FenceRow {
    pub app_id: String,
    pub fence_id: String,
    pub idem_key: String,
    pub principal_id: String,
    pub state: String,
    pub prior_state: String,
    pub prior_desired: String,
    pub hold_state: String,
    pub detail: String,
    pub started_at: String,
    pub updated_at: String,
    pub quiesced_at: Option<String>,
    pub resumed_at: Option<String>,
}

impl FenceRow {
    pub fn fence_state(&self) -> Option<FenceState> {
        FenceState::parse(&self.state)
    }

    /// Whether this row is a live hold (a malformed state reads as a hold:
    /// fail closed).
    pub fn blocks_writers(&self) -> bool {
        self.fence_state().is_none_or(FenceState::blocks_writers)
    }
}

const SELECT_BY_APP: &str = "SELECT app_id, fence_id, idem_key, principal_id, state, prior_state, \
     prior_desired, hold_state, detail, started_at, updated_at, quiesced_at, resumed_at \
     FROM project_fence WHERE app_id = ?";

/// The project's fence row, released or not.
pub async fn get(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Option<FenceRow>> {
    sqlx::query_as::<_, FenceRow>(SELECT_BY_APP)
        .bind(app_id)
        .fetch_optional(pool)
        .await
}

/// The row only when it still blocks writers. This is the check every writer
/// path makes; a `resumed` row is released.
pub async fn active(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Option<FenceRow>> {
    Ok(get(pool, app_id).await?.filter(FenceRow::blocks_writers))
}

/// A settings write refused because the project is fenced for migration.
/// `Sql` keeps a real database failure distinct from the refusal, so callers
/// never turn a broken read into an admission.
#[derive(Debug)]
pub enum WriteRefusal {
    Fenced(Box<FenceRow>),
    Embargoed(Box<crate::db::embargo::Row>),
    Sql(sqlx::Error),
}

impl WriteRefusal {
    /// The live row that refused the write, if this was a fence refusal.
    /// Test-only convenience: production callers map the refusal through
    /// `service::fence::write_refusal`.
    #[cfg(test)]
    pub fn fenced(&self) -> Option<&FenceRow> {
        match self {
            WriteRefusal::Fenced(row) => Some(row.as_ref()),
            WriteRefusal::Embargoed(_) | WriteRefusal::Sql(_) => None,
        }
    }
}

impl std::fmt::Display for WriteRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteRefusal::Fenced(row) => write!(
                f,
                "project is quiesced for migration (fence {} is {}); resume it before writing",
                row.fence_id, row.state
            ),
            WriteRefusal::Embargoed(row) => write!(
                f,
                "project is a transfer destination (embargo {} is {} for operation {}); release it before writing",
                row.generation, row.phase, row.operation_key
            ),
            WriteRefusal::Sql(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for WriteRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WriteRefusal::Fenced(_) | WriteRefusal::Embargoed(_) => None,
            WriteRefusal::Sql(e) => Some(e),
        }
    }
}

impl From<sqlx::Error> for WriteRefusal {
    fn from(error: sqlx::Error) -> Self {
        WriteRefusal::Sql(error)
    }
}

/// Start one write transaction for a mutation the transfer export reads
/// (env values, sealed secrets, limit policy).
///
/// The transaction takes SQLite's write lock (`BEGIN IMMEDIATE`) *before*
/// reading the fence row, and the mutation commits inside it. That ordering is
/// the guarantee the route-level `require_writable` check cannot give: a write
/// either holds the lock first — so `mark_quiesced`, which needs the same
/// lock, serializes behind its commit and the value is part of the certified
/// snapshot — or it reads the committed live row and refuses without writing
/// anything. Check-then-write in two statements has neither property.
pub async fn begin_write(
    pool: &SqlitePool,
    app_id: &str,
) -> Result<sqlx::Transaction<'static, Sqlite>, WriteRefusal> {
    let mut tx = crate::authority::begin_immediate(pool)
        .await
        .map_err(WriteRefusal::Sql)?;
    ensure_unfenced(&mut *tx, app_id).await?;
    if let Some(row) = crate::db::embargo::blocking(&mut *tx, app_id)
        .await
        .map_err(WriteRefusal::Sql)?
    {
        tx.rollback().await.map_err(WriteRefusal::Sql)?;
        return Err(WriteRefusal::Embargoed(Box::new(row)));
    }
    Ok(tx)
}

/// The fence read inside an already-open `BEGIN IMMEDIATE` transaction. The
/// caller owns the lock ordering; this only reads.
async fn ensure_unfenced<'e, E>(db: E, app_id: &str) -> Result<(), WriteRefusal>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, FenceRow>(SELECT_BY_APP)
        .bind(app_id)
        .fetch_optional(db)
        .await
        .map_err(WriteRefusal::Sql)?;
    match row {
        Some(row) if row.blocks_writers() => Err(WriteRefusal::Fenced(Box::new(row))),
        _ => Ok(()),
    }
}

/// Every project currently fenced, for readers that build a whole-table view
/// (the edge route push omits look tokens for these).
pub async fn blocked_ids(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT app_id FROM project_fence WHERE state <> 'resumed'")
        .fetch_all(pool)
        .await
}

/// What a begin found: a fresh row this call inserted, or the row that was
/// already there (the caller decides whether it is this call's retry).
pub enum BeginFence {
    Started(FenceRow),
    Existing(FenceRow),
}

/// Start a quiesce: under one immediate transaction, read the current edge
/// state and desired intent, insert the fence row, hold the edge and stop the
/// intent. The row and both consequences commit together, so no writer (and no
/// state patch) can observe a half-applied hold; the prior values the resume
/// must restore are captured from the same snapshot.
///
/// An existing row is never overwritten here: a competing quiesce with a
/// different key must conflict, and one with the same key must reconcile.
pub async fn begin(
    pool: &SqlitePool,
    app_id: &str,
    fence_id: &str,
    idem_key: &str,
    principal_id: &str,
) -> sqlx::Result<BeginFence> {
    let mut tx = crate::authority::begin_immediate(pool).await?;
    let existing = sqlx::query_as::<_, FenceRow>(SELECT_BY_APP)
        .bind(app_id)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(row) = existing {
        if row.fence_state() != Some(FenceState::Resumed) || row.idem_key == idem_key {
            // A live fence is never overwritten; a released one is returned
            // when the caller reuses its own key (the service answers the
            // "already resumed" conflict).
            tx.commit().await?;
            return Ok(BeginFence::Existing(row));
        }
        // A new operation after a completed resume: drop the released row
        // and capture the restored state as this fence's prior snapshot.
        sqlx::query("DELETE FROM project_fence WHERE app_id = ?")
            .bind(app_id)
            .execute(&mut *tx)
            .await?;
    }
    let prior_state: Option<(String,)> =
        sqlx::query_as("SELECT state FROM project_state WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await?;
    let prior_desired: Option<(String,)> =
        sqlx::query_as("SELECT desired_state FROM app WHERE id = ?")
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await?;
    // The app row vanished between the caller's lookup and this transaction:
    // roll back (no fence for a project that is gone) and report it.
    let Some((prior_desired,)) = prior_desired else {
        tx.rollback().await?;
        return Err(sqlx::Error::RowNotFound);
    };
    let prior_state = prior_state
        .map(|(state,)| state)
        .unwrap_or_else(|| "active".into());
    let now = now_iso();
    sqlx::query(
        "INSERT INTO project_fence (app_id, fence_id, idem_key, principal_id, state, prior_state, \
         prior_desired, hold_state, detail, started_at, updated_at, quiesced_at, resumed_at) \
         VALUES (?, ?, ?, ?, 'quiescing', ?, ?, ?, '', ?, ?, NULL, NULL)",
    )
    .bind(app_id)
    .bind(fence_id)
    .bind(idem_key)
    .bind(principal_id)
    .bind(&prior_state)
    .bind(&prior_desired)
    .bind(HOLD_STATE)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO project_state (app_id, state, updated_at, updated_by) VALUES (?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET state = excluded.state, updated_at = excluded.updated_at, \
         updated_by = excluded.updated_by",
    )
    .bind(app_id)
    .bind(HOLD_STATE)
    .bind(&now)
    .bind(principal_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE app SET desired_state = 'stopped', asleep_since = NULL, updated_at = ? WHERE id = ?",
    )
    .bind(&now)
    .bind(app_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(BeginFence::Started(FenceRow {
        app_id: app_id.to_string(),
        fence_id: fence_id.to_string(),
        idem_key: idem_key.to_string(),
        principal_id: principal_id.to_string(),
        state: FenceState::Quiescing.as_str().to_string(),
        prior_state,
        prior_desired,
        hold_state: HOLD_STATE.to_string(),
        detail: String::new(),
        started_at: now.clone(),
        updated_at: now,
        quiesced_at: None,
        resumed_at: None,
    }))
}

/// The certified transition, guarded in the same statement as the state it
/// certifies: a resume that moved the row to `resuming`/`resumed` between the
/// drain observation and this write makes it return `None`, and the caller
/// must not answer with a certified receipt for a state it did not own.
#[cfg(test)]
pub async fn mark_quiesced(
    pool: &SqlitePool,
    app_id: &str,
    fence_id: &str,
    detail: &str,
) -> sqlx::Result<Option<FenceRow>> {
    let now = now_iso();
    sqlx::query_as::<_, FenceRow>(
        "UPDATE project_fence SET state = 'quiesced', detail = ?, quiesced_at = ?, updated_at = ? \
         WHERE app_id = ? AND fence_id = ? AND state = 'quiescing' \
         RETURNING app_id, fence_id, idem_key, principal_id, state, prior_state, prior_desired, \
         hold_state, detail, started_at, updated_at, quiesced_at, resumed_at",
    )
    .bind(detail)
    .bind(&now)
    .bind(&now)
    .bind(app_id)
    .bind(fence_id)
    .fetch_optional(pool)
    .await
}

/// What a guarded certification found when it looked for unsettled backend
/// writes.
#[derive(Debug)]
pub enum CertifyOutcome {
    /// No durable intent was armed for the project: the row moved to
    /// `quiesced` in the same transaction.
    Certified(Box<FenceRow>),
    /// At least one backend write still has an unsettled remote outcome; the
    /// row stayed `quiescing`. The count is operator-safe (no key or body).
    Unsettled(i64),
    /// A resume moved the row between the drain observation and this write.
    Lost,
}

/// The certified transition guarded atomically on no unsettled data intent.
///
/// The count and the state update share one `BEGIN IMMEDIATE` transaction, so
/// a concurrent process arming an intent either commits before this check
/// (which sees the row) or waits until after the transition (where the fence
/// row it reads is no longer quiescing and its arm refuses). The guarded
/// `state = 'quiescing'` predicate still protects against a concurrent resume.
pub async fn mark_quiesced_if_data_clear(
    pool: &SqlitePool,
    app_id: &str,
    fence_id: &str,
    detail: &str,
) -> sqlx::Result<CertifyOutcome> {
    let mut tx = crate::authority::begin_immediate(pool).await?;
    let unsettled: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM project_data_intent WHERE app_id = ?")
            .bind(app_id)
            .fetch_one(&mut *tx)
            .await?;
    if unsettled > 0 {
        tx.rollback().await?;
        return Ok(CertifyOutcome::Unsettled(unsettled));
    }
    let now = now_iso();
    let row = sqlx::query_as::<_, FenceRow>(
        "UPDATE project_fence SET state = 'quiesced', detail = ?, quiesced_at = ?, updated_at = ? \
         WHERE app_id = ? AND fence_id = ? AND state = 'quiescing' \
         RETURNING app_id, fence_id, idem_key, principal_id, state, prior_state, prior_desired, \
         hold_state, detail, started_at, updated_at, quiesced_at, resumed_at",
    )
    .bind(detail)
    .bind(&now)
    .bind(&now)
    .bind(app_id)
    .bind(fence_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        tx.rollback().await?;
        return Ok(CertifyOutcome::Lost);
    };
    tx.commit().await?;
    Ok(CertifyOutcome::Certified(Box::new(row)))
}

/// Record the pending stop detail without leaving `quiescing` (a retry
/// reconciles it). Best-effort: a failed detail write must not fail the
/// request that already decided the fence is incomplete.
pub async fn note_pending(
    pool: &SqlitePool,
    app_id: &str,
    fence_id: &str,
    detail: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE project_fence SET detail = ?, updated_at = ? \
         WHERE app_id = ? AND fence_id = ? AND state = 'quiescing'",
    )
    .bind(detail)
    .bind(now_iso())
    .bind(app_id)
    .bind(fence_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Enter `resuming`. Only an exact fence id in an active state may move; a
/// concurrent resume for the same fence is reconciled by the caller's read.
pub async fn begin_resume(pool: &SqlitePool, app_id: &str, fence_id: &str) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "UPDATE project_fence SET state = 'resuming', updated_at = ? \
         WHERE app_id = ? AND fence_id = ? AND state IN ('quiescing', 'quiesced')",
    )
    .bind(now_iso())
    .bind(app_id)
    .bind(fence_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Restore the agreed edge state and desired intent, then release the row —
/// one immediate transaction, so a crash cannot restore half the project or
/// leave a running intention beside a released fence.
pub async fn finish_resume(
    pool: &SqlitePool,
    app_id: &str,
    fence_id: &str,
    prior_state: &str,
    prior_desired: &str,
) -> sqlx::Result<bool> {
    let mut tx = crate::authority::begin_immediate(pool).await?;
    let now = now_iso();
    let moved = sqlx::query(
        "UPDATE project_fence SET state = 'resumed', resumed_at = ?, updated_at = ? \
         WHERE app_id = ? AND fence_id = ? AND state IN ('quiescing', 'quiesced', 'resuming')",
    )
    .bind(&now)
    .bind(&now)
    .bind(app_id)
    .bind(fence_id)
    .execute(&mut *tx)
    .await?;
    if moved.rows_affected() == 0 {
        tx.rollback().await?;
        return Ok(false);
    }
    if prior_state == "active" {
        sqlx::query("DELETE FROM project_state WHERE app_id = ?")
            .bind(app_id)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query(
            "INSERT INTO project_state (app_id, state, updated_at, updated_by) VALUES (?, ?, ?, '') \
             ON CONFLICT(app_id) DO UPDATE SET state = excluded.state, updated_at = excluded.updated_at, \
             updated_by = excluded.updated_by",
        )
        .bind(app_id)
        .bind(prior_state)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "UPDATE app SET desired_state = ?, asleep_since = NULL, \
         woke_at = CASE WHEN ? = 'running' THEN ? ELSE woke_at END, updated_at = ? WHERE id = ?",
    )
    .bind(prior_desired)
    .bind(prior_desired)
    .bind(&now)
    .bind(&now)
    .bind(app_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::models::DesiredState;

    async fn pool() -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new("noite-fence");
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        (crate::db::connect(&url).await.expect("connect"), guard)
    }

    async fn seed(pool: &SqlitePool, id: &str) -> crate::models::App {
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
        crate::db::get_app(pool, id)
            .await
            .expect("read")
            .expect("row")
    }

    #[tokio::test]
    async fn begin_holds_edge_stops_intent_and_captures_prior() {
        let (pool, _guard) = pool().await;
        let app = seed(&pool, "move").await;
        crate::db::set_project_state(&pool, &app.id, "sleeping", "test")
            .await
            .expect("prior state");
        let BeginFence::Started(row) = begin(&pool, &app.id, "f1", "k1", "svc")
            .await
            .expect("begin")
        else {
            panic!("fresh fence");
        };
        assert_eq!(row.prior_state, "sleeping");
        assert_eq!(row.prior_desired, DesiredState::Running.as_str());
        assert_eq!(
            crate::db::get_project_state(&pool, &app.id).await.unwrap(),
            HOLD_STATE
        );
        assert_eq!(
            crate::db::get_app(&pool, &app.id)
                .await
                .unwrap()
                .unwrap()
                .desired(),
            DesiredState::Stopped
        );
        assert!(active(&pool, &app.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn guarded_certification_waits_for_every_data_intent() {
        let (pool, _guard) = pool().await;
        let app = seed(&pool, "move").await;
        // An intent the request armed before the hold committed: the arm
        // itself would refuse once the fence row is live, so create it first.
        let armed = crate::db::intent::arm(&pool, &app.id, crate::db::intent::Operation::Put)
            .await
            .expect("armed intent");
        let _ = begin(&pool, &app.id, "f1", "k1", "svc")
            .await
            .expect("begin");
        match mark_quiesced_if_data_clear(&pool, &app.id, "f1", "stopped")
            .await
            .expect("guarded certification")
        {
            CertifyOutcome::Unsettled(count) => assert_eq!(count, 1),
            other => panic!("an armed intent must block certification: {other:?}"),
        }
        let row = get(&pool, &app.id).await.unwrap().expect("row");
        assert_eq!(row.fence_state(), Some(FenceState::Quiescing));

        crate::db::intent::clear(&pool, &armed)
            .await
            .expect("clear intent");
        match mark_quiesced_if_data_clear(&pool, &app.id, "f1", "stopped")
            .await
            .expect("guarded certification")
        {
            CertifyOutcome::Certified(row) => {
                assert_eq!(row.fence_state(), Some(FenceState::Quiesced))
            }
            other => panic!("a clear project must certify: {other:?}"),
        }
        assert!(matches!(
            mark_quiesced_if_data_clear(&pool, &app.id, "f1", "again")
                .await
                .expect("replay"),
            CertifyOutcome::Lost
        ));
    }

    #[tokio::test]
    async fn begin_never_overwrites_a_live_fence() {
        let (pool, _guard) = pool().await;
        let app = seed(&pool, "move").await;
        let _ = begin(&pool, &app.id, "f1", "k1", "svc")
            .await
            .expect("first");
        let BeginFence::Existing(row) = begin(&pool, &app.id, "f2", "k2", "other")
            .await
            .expect("second")
        else {
            panic!("existing fence must win");
        };
        assert_eq!(row.fence_id, "f1");
        assert_eq!(row.idem_key, "k1");
    }

    #[tokio::test]
    async fn resume_restores_the_agreed_state_and_releases_the_row() {
        let (pool, _guard) = pool().await;
        let app = seed(&pool, "move").await;
        let BeginFence::Started(row) = begin(&pool, &app.id, "f1", "k1", "svc").await.unwrap()
        else {
            panic!("fresh")
        };
        assert!(mark_quiesced(&pool, &app.id, "f1", "stopped")
            .await
            .unwrap()
            .is_some());
        assert!(begin_resume(&pool, &app.id, "f1").await.unwrap());
        assert!(finish_resume(
            &pool,
            &app.id,
            &row.fence_id,
            &row.prior_state,
            &row.prior_desired
        )
        .await
        .unwrap());
        assert_eq!(
            crate::db::get_project_state(&pool, &app.id).await.unwrap(),
            "active"
        );
        assert_eq!(
            crate::db::get_app(&pool, &app.id)
                .await
                .unwrap()
                .unwrap()
                .desired(),
            DesiredState::Running
        );
        assert!(active(&pool, &app.id).await.unwrap().is_none());
        let row = get(&pool, &app.id)
            .await
            .unwrap()
            .expect("row kept for replay");
        assert_eq!(row.fence_state(), Some(FenceState::Resumed));
    }

    #[tokio::test]
    async fn a_new_key_after_resume_starts_a_fresh_fence() {
        let (pool, _guard) = pool().await;
        let app = seed(&pool, "move").await;
        let _ = begin(&pool, &app.id, "f1", "k1", "svc").await.unwrap();
        assert!(begin_resume(&pool, &app.id, "f1").await.unwrap());
        assert!(finish_resume(&pool, &app.id, "f1", "active", "running")
            .await
            .unwrap());

        // Reusing the released operation's key reconciles the released row;
        // the service answers "already resumed; use a new key".
        let BeginFence::Existing(row) = begin(&pool, &app.id, "f2", "k1", "svc").await.unwrap()
        else {
            panic!("same key must not start a new fence");
        };
        assert_eq!(row.fence_id, "f1");
        assert_eq!(row.fence_state(), Some(FenceState::Resumed));

        // A new operation replaces the released row and captures the
        // restored lifecycle as its own prior snapshot.
        let BeginFence::Started(fresh) = begin(&pool, &app.id, "f2", "k2", "svc").await.unwrap()
        else {
            panic!("a new key starts a new fence");
        };
        assert_eq!(fresh.fence_id, "f2");
        assert_eq!(fresh.prior_state, "active");
        assert_eq!(fresh.prior_desired, DesiredState::Running.as_str());
        assert!(active(&pool, &app.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn stale_fence_ids_never_move_the_row() {
        let (pool, _guard) = pool().await;
        let app = seed(&pool, "move").await;
        let _ = begin(&pool, &app.id, "f1", "k1", "svc").await.unwrap();
        assert!(!begin_resume(&pool, &app.id, "old").await.unwrap());
        assert!(mark_quiesced(&pool, &app.id, "old", "x")
            .await
            .unwrap()
            .is_none());
        let row = get(&pool, &app.id).await.unwrap().expect("row");
        assert_eq!(row.fence_state(), Some(FenceState::Quiescing));
    }

    /// A guarded write holds SQLite's write lock from the fence read to its
    /// commit. While it is open the fence cannot even insert its row, so
    /// certification cannot pass an admitted write; once the write commits,
    /// the fence certifies a snapshot that contains it. No sleeps: the
    /// second pool's zero busy timeout makes the lock conflict immediate.
    #[tokio::test]
    async fn guarded_write_serializes_before_certification() {
        let pool = {
            let guard = crate::testutil::TempDir::new("noite-fence-guard");
            let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
            (crate::db::connect(&url).await.expect("connect"), url, guard)
        };
        let (pool, url, _guard) = pool;
        let app = seed(&pool, "move").await;

        let mut writer = match begin_write(&pool, &app.id).await {
            Ok(tx) => tx,
            Err(e) => panic!("unfenced write must be admitted: {e}"),
        };
        sqlx::query(
            "INSERT INTO app_env (app_id, name, value, updated_at, source) \
             VALUES (?, 'K', 'V', 't', '')",
        )
        .bind(&app.id)
        .execute(&mut *writer)
        .await
        .expect("stage write");

        let impatient = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(|conn: &mut sqlx::SqliteConnection, _| {
                Box::pin(async move {
                    sqlx::query("PRAGMA busy_timeout = 0")
                        .execute(&mut *conn)
                        .await?;
                    Ok::<_, sqlx::Error>(())
                })
            })
            .connect(&url)
            .await
            .expect("connect impatient");
        let blocked = match begin(&impatient, &app.id, "f1", "k1", "svc").await {
            Err(e) => e,
            Ok(_) => panic!("fence must not begin over an open writer"),
        };
        let message = format!("{blocked}");
        assert!(
            message.contains("locked") || message.contains("busy"),
            "expected a lock conflict, got {message}"
        );

        writer.commit().await.expect("commit admitted write");
        assert!(matches!(
            begin(&pool, &app.id, "f1", "k1", "svc")
                .await
                .expect("fence begins after the write"),
            BeginFence::Started(_)
        ));
        // `quiescing` already refuses: the hold begins before certification.
        let early = match begin_write(&pool, &app.id).await {
            Err(e) => e,
            Ok(_) => panic!("quiescing write must be refused"),
        };
        assert_eq!(
            early.fenced().map(|row| row.state.as_str()),
            Some("quiescing")
        );
        assert!(mark_quiesced(&pool, &app.id, "f1", "stopped")
            .await
            .unwrap()
            .is_some());
        let (value,): (String,) =
            sqlx::query_as("SELECT value FROM app_env WHERE app_id = ? AND name = 'K'")
                .bind(&app.id)
                .fetch_one(&pool)
                .await
                .expect("certified snapshot holds the admitted write");
        assert_eq!(value, "V");

        // After certification the same guarded write refuses without writing.
        let refused = match begin_write(&pool, &app.id).await {
            Err(e) => e,
            Ok(_) => panic!("fenced write must be refused"),
        };
        let row = refused.fenced().expect("fence refusal");
        assert_eq!(row.fence_id, "f1");
        assert_eq!(row.state, "quiesced");

        // A real database failure is never folded into the fence refusal.
        pool.close().await;
        assert!(matches!(
            begin_write(&pool, &app.id).await,
            Err(WriteRefusal::Sql(_))
        ));
    }
}
