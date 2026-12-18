//! Guarded SQLite writers for unified targets (stack spec §3.1–§3.2, §9.2).
//!
//! Every mutation reports `Applied` / `Refused` (or `Coalesced` for a
//! same-SHA no-op); nothing here sets a status unconditionally. Two fences
//! compose on every write:
//!
//! 1. **Generation fence.** `advance_desired` bumps `current_generation`.
//!    Every async completion (`transition`, `try_activate`) carries the
//!    generation it started under and is refused stale when the target moved
//!    on. A stale writer therefore cannot flip the serving pointer, rewrite
//!    history, or resurrect a superseded row.
//! 2. **Transition table.** The status write carries
//!    [`TargetDeployStatus::predecessors`](super::status::TargetDeployStatus)
//!    as `status IN (…)`, so a row closed by one path refuses a late write
//!    from another.
//!
//! `desired_sha` (what the target wants) and `serving_sha` (what serves
//! traffic) are distinct columns: advancing the desired SHA never moves the
//! serving pointer; only [`try_activate`] — generation matches, row in
//! `Activating` — moves both, atomically, in one IMMEDIATE transaction.
//!
//! Route publication lives outside this module on purpose. Activation
//! persists the desired edge state in SQL; the existing single publisher
//! (owning `host/edge_table`) reads the committed [`routable_state`] and
//! enforces the generation at push time (or serializes its push with target
//! transitions). This module never accepts a deployment-captured publish
//! closure: a closure committed at generation N could otherwise push its
//! route after generation N+1 already activated.
//!
//! Operator authority (§3.2): [`record_pin`] stores `pinned_reason` /
//! `pinned_sha`; [`advance_desired`] refuses the pinned SHA until
//! [`resume_target`] clears it or a genuinely new upstream SHA supersedes it.

use sqlx::SqlitePool;

use super::status::{PinReason, TargetDeployStatus, TargetIntent, TargetKind};

/// DDL for these tables (`schema.targets.sql`), applied idempotently. The
/// parent boot applies it after `schema.sql`; tests apply it directly so the
/// suite stays green before and after the boot wiring lands.
pub static SCHEMA_TARGETS: &str = include_str!("../../schema.targets.sql");

pub async fn apply_schema(pool: &SqlitePool) -> sqlx::Result<()> {
    sqlx::raw_sql(SCHEMA_TARGETS).execute(pool).await?;
    Ok(())
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// One `BEGIN IMMEDIATE` transaction: the RESERVED lock is taken up front,
/// so concurrent read-then-write transactions serialize instead of racing
/// the lock upgrade under WAL. (`pool.begin()` starts DEFERRED, which lets
/// two writers both read and then collide on the first write.) This uses
/// the same managed transaction as every other writer in the tree
/// (`pool.begin_with("BEGIN IMMEDIATE")`, cf. `authority`), so the
/// executor impls and the commit/rollback contract are sqlx's own. Every
/// path commits (a no-op when read-only) or rolls back; `finish` is the
/// only exit so a `?` inside a body can never leak the lock.
struct ImmediateTx<'p> {
    tx: Option<Conn<'p>>,
}

/// A managed immediate transaction. `&mut *tx` dereferences to the live
/// transaction, exactly like the `Transaction` in the existing writers.
type Conn<'p> = sqlx::Transaction<'p, sqlx::Sqlite>;

impl<'p> ImmediateTx<'p> {
    async fn begin(pool: &'p SqlitePool) -> sqlx::Result<Self> {
        let tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        Ok(Self { tx: Some(tx) })
    }

    fn conn(&mut self) -> &mut Conn<'p> {
        self.tx.as_mut().expect("open immediate transaction")
    }

    async fn commit(mut self) -> sqlx::Result<()> {
        let tx = self.tx.take().expect("open immediate transaction");
        tx.commit().await?;
        Ok(())
    }

    async fn rollback(mut self) -> sqlx::Result<()> {
        let tx = self.tx.take().expect("open immediate transaction");
        tx.rollback().await?;
        Ok(())
    }
}

/// The single exit for every guarded writer below: commit the (possibly
/// read-only) transaction on success, roll it back on error.
async fn finish<T>(tx: ImmediateTx<'_>, outcome: sqlx::Result<T>) -> sqlx::Result<T> {
    match outcome {
        Ok(done) => {
            tx.commit().await?;
            Ok(done)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

/// One routable target: the app's production row or one preview row per
/// source ref. `desired_sha` is what the target wants; `serving_sha` is what
/// serves traffic (NULL = never routed).
// REMAINDER (Delivery): the writer-owned columns are live; these read-only
// projections are consumed by the activation publisher + reconciler loop.
#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeploymentTarget {
    pub id: String,
    pub app_id: String,
    pub kind: TargetKind,
    pub source_ref: String,
    pub desired_sha: Option<String>,
    pub current_generation: i64,
    pub serving_sha: Option<String>,
    pub serving_deployment_id: Option<String>,
    pub pinned_sha: Option<String>,
    pub pinned_reason: Option<PinReason>,
    pub created_at: String,
    pub updated_at: String,
}

/// One immutable attempt to move a target toward `desired_sha`.
// REMAINDER (Delivery): read-only projections for the activation publisher
// + reconciler loop.
#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TargetDeployment {
    pub id: String,
    pub target_id: String,
    pub generation: i64,
    pub sha: String,
    pub intent: TargetIntent,
    pub status: TargetDeployStatus,
    pub error: Option<String>,
    /// The v1 `deploy` row this attempt drives, recorded when the run starts.
    /// `None` while queued (or on rows that predate the link).
    pub deploy_id: Option<String>,
    /// Opaque fingerprint of the exact effective config this attempt
    /// activated, written atomically with the serving flip. `None` is
    /// legacy/unproven; the no-config value is a non-NULL fingerprint.
    pub activated_config_fingerprint: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

const TARGET_COLS: &str = "id, app_id, kind, source_ref, desired_sha, current_generation, \
     serving_sha, serving_deployment_id, pinned_sha, pinned_reason, created_at, updated_at";

const DEPLOYMENT_COLS: &str = "id, target_id, generation, sha, intent, status, error, deploy_id, \
     activated_config_fingerprint, created_at, updated_at";

/// Get-or-create the app's single production target
/// (`source_ref = 'production'`). Concurrent callers converge on one row via
/// the `(app_id, source_ref)` unique constraint.
pub async fn ensure_production_target(
    pool: &SqlitePool,
    app_id: &str,
) -> sqlx::Result<DeploymentTarget> {
    ensure_target(pool, app_id, TargetKind::Production, "production").await
}

/// Get-or-create one preview target for `(app_id, source_ref)`.
pub async fn ensure_preview_target(
    pool: &SqlitePool,
    app_id: &str,
    source_ref: &str,
) -> sqlx::Result<DeploymentTarget> {
    ensure_target(pool, app_id, TargetKind::Preview, source_ref).await
}

async fn ensure_target(
    pool: &SqlitePool,
    app_id: &str,
    kind: TargetKind,
    source_ref: &str,
) -> sqlx::Result<DeploymentTarget> {
    let now = now_iso();
    sqlx::query(
        "INSERT INTO deployment_target (id, app_id, kind, source_ref, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT(app_id, source_ref) DO NOTHING",
    )
    .bind(new_id())
    .bind(app_id)
    .bind(kind)
    .bind(source_ref)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TARGET_COLS} FROM deployment_target WHERE app_id = ? AND source_ref = ?"
    )))
    .bind(app_id)
    .bind(source_ref)
    .fetch_one(pool)
    .await
}

/// Read one target by id.
pub async fn get_target(
    pool: &SqlitePool,
    target_id: &str,
) -> sqlx::Result<Option<DeploymentTarget>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TARGET_COLS} FROM deployment_target WHERE id = ?"
    )))
    .bind(target_id)
    .fetch_optional(pool)
    .await
}

/// Read one attempt by id.
pub async fn get_deployment(
    pool: &SqlitePool,
    deployment_id: &str,
) -> sqlx::Result<Option<TargetDeployment>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {DEPLOYMENT_COLS} FROM target_deployment WHERE id = ?"
    )))
    .bind(deployment_id)
    .fetch_optional(pool)
    .await
}

/// The newest in-flight attempt on one target (`queued`…`activating`), if
/// any: a second deploy POST while this row drives is a 409 (`deploy in
/// progress`), never a supersede — the conflict names the winning attempt.
/// Superseded-but-still-driving rows count: they still own the pipeline.
pub async fn in_flight_deployment(
    pool: &SqlitePool,
    target_id: &str,
) -> sqlx::Result<Option<TargetDeployment>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {DEPLOYMENT_COLS} FROM target_deployment \
         WHERE target_id = ? \
         AND status IN ('queued','building','checking','staging','migrating','activating') \
         ORDER BY generation DESC, rowid DESC LIMIT 1"
    )))
    .bind(target_id)
    .fetch_optional(pool)
    .await
}

/// Record the grant principal that created one attempt. The first writer
/// wins (`INSERT OR IGNORE`): a coalesced trigger onto an already-live
/// attempt never rewrites who started it.
pub async fn record_deployment_actor(
    pool: &SqlitePool,
    deployment_id: &str,
    principal_id: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO deployment_actor (deployment_id, principal_id, created_at) \
         VALUES (?, ?, ?)",
    )
    .bind(deployment_id)
    .bind(principal_id)
    .bind(now_iso())
    .execute(pool)
    .await?;
    Ok(())
}

/// Read the live attempt for one generation: the newest in-flight row
/// (`queued`…`activating`) at exactly that generation. The pipeline adopts
/// this row when [`advance_desired`] coalesces (same SHA already running)
/// so two serialized runs never drive two rows for one SHA.
pub async fn open_deployment(
    pool: &SqlitePool,
    target_id: &str,
    generation: i64,
) -> sqlx::Result<Option<TargetDeployment>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {DEPLOYMENT_COLS} FROM target_deployment \
         WHERE target_id = ? AND generation = ? \
         AND status IN ('queued','building','checking','staging','migrating','activating') \
         ORDER BY rowid DESC LIMIT 1"
    )))
    .bind(target_id)
    .bind(generation)
    .fetch_optional(pool)
    .await
}

/// The driver's next unit of work on one target: the oldest `queued`
/// attempt at exactly the target's `current_generation`, FIFO. Older
/// generations were superseded when the target advanced, so they are
/// never driven — a stale row can neither activate nor publish.
// REMAINDER (SideProvisioner): the pipeline driver claims queued work
// through this so the generation fence refuses superseded rows; the
// trigger read-back keeps `open_deployment` (it adopts the in-flight
// row at any stage, which this queued-only query must not replace).
#[allow(dead_code)]
pub async fn next_queued(
    pool: &SqlitePool,
    target_id: &str,
) -> sqlx::Result<Option<TargetDeployment>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {DEPLOYMENT_COLS} FROM target_deployment \
         WHERE target_id = ? AND status = 'queued' \
         AND generation = (SELECT current_generation FROM deployment_target WHERE id = ?) \
         ORDER BY created_at ASC, rowid ASC LIMIT 1"
    )))
    .bind(target_id)
    .bind(target_id)
    .fetch_optional(pool)
    .await
}

/// Every queued unit of driver work, oldest first: attempts still `queued`
/// at exactly their target's `current_generation`, across all targets.
/// Superseded rows (an older generation) are never returned, so a stale row
/// can neither activate nor publish. Bounded FIFO: the driver takes at most
/// `limit` per tick.
pub async fn queued_attempts(
    pool: &SqlitePool,
    limit: usize,
) -> sqlx::Result<Vec<TargetDeployment>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {DEPLOYMENT_COLS} FROM target_deployment d \
         WHERE d.status = 'queued' \
         AND d.generation = (SELECT current_generation FROM deployment_target WHERE id = d.target_id) \
         ORDER BY d.created_at ASC, d.rowid ASC LIMIT ?"
    )))
    .bind(limit.max(1) as i64)
    .fetch_all(pool)
    .await
}

/// Supersede one attempt the driver claimed but lost: a newer generation won
/// the target between the claim and the first stage, so the owned row must
/// not stay in-flight. No generation check — the caller already observed the
/// target move on. Only in-flight rows move; a terminal row is untouched.
pub async fn supersede_claim(
    pool: &SqlitePool,
    target_id: &str,
    deployment_id: &str,
) -> sqlx::Result<bool> {
    let updated = sqlx::query(
        "UPDATE target_deployment SET status = 'superseded', updated_at = ? \
         WHERE id = ? AND target_id = ? \
         AND status IN ('queued','building','checking','staging','migrating','activating')",
    )
    .bind(now_iso())
    .bind(deployment_id)
    .bind(target_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

/// Remember which v1 `deploy` row drives one attempt: the pipeline records
/// the row it creates or continues when the run starts, so the v2 log read
/// serves exactly that row's text instead of borrowing a same-SHA row from
/// another target or run. First writer wins: a retry records the same id,
/// and a concurrent run for another row can never overwrite the link. The
/// generation must still match, so a stale completion cannot pin a row to a
/// superseded attempt. `true` = the link landed.
pub async fn record_attempt_deploy_id(
    pool: &SqlitePool,
    target_id: &str,
    deployment_id: &str,
    expected_generation: i64,
    deploy_id: &str,
) -> sqlx::Result<bool> {
    let updated = sqlx::query(
        "UPDATE target_deployment SET deploy_id = ?, updated_at = ? \
         WHERE id = ? AND target_id = ? AND generation = ? AND deploy_id IS NULL",
    )
    .bind(deploy_id)
    .bind(now_iso())
    .bind(deployment_id)
    .bind(target_id)
    .bind(expected_generation)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

/// What one [`advance_desired`] (or [`advance_desired_unless_in_flight`]) did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdvanceOutcome {
    /// New generation allocated, older queued rows superseded, fresh `Queued`
    /// attempt inserted — all in one transaction.
    Advanced {
        generation: i64,
        deployment_id: String,
    },
    /// The SHA already has an in-flight attempt: no bump, no new row.
    CoalescedSameSha { generation: i64 },
    /// The SHA is the pinned (stopped/rolled-back) tip: resume first, or
    /// observe a newer upstream SHA.
    RefusedPinned { pinned_sha: Option<String> },
    /// A different SHA already drives this target: the caller names the
    /// winner instead of forking a second attempt. Only the strict entry
    /// point reports this; the reconciler-facing one supersedes.
    RefusedInFlight { deployment_id: String },
}

impl AdvanceOutcome {
    /// True when the observation moved the target: a fresh generation was
    /// allocated (`CoalescedSameSha` and `RefusedPinned` change nothing).
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Advanced { .. })
    }
}

/// Observe an upstream SHA on a target: bump the generation, coalesce older
/// queued attempts to `Superseded`, and queue one fresh attempt — atomically.
/// A repeated observation of an already in-flight SHA coalesces to a no-op
pub async fn advance_desired(
    pool: &SqlitePool,
    target_id: &str,
    sha: &str,
    intent: TargetIntent,
) -> sqlx::Result<AdvanceOutcome> {
    let mut tx = ImmediateTx::begin(pool).await?;
    let outcome = advance_desired_inner(tx.conn(), target_id, sha, intent, None, None).await;
    finish(tx, outcome).await
}

/// The upload path's strict advance: identical to [`advance_desired`], except
/// a different SHA already driving the target refuses instead of being
/// superseded. The check runs inside the same `BEGIN IMMEDIATE` transaction
/// as the bump, so two concurrent POSTs cannot both pass the pre-stage
/// conflict read and then fork two attempts: the loser names the winner in
/// [`AdvanceOutcome::RefusedInFlight`]. The v2 trigger/rollback and fence
/// entries keep the superseding entry point — newer upstream SHAs must win
/// there, and only one legacy run holds the app lock at a time. Rows the
/// orphan sweep would close (no live token, no progress for the stall
/// budget — a restart left them behind) do not refuse: they close in this
/// same transaction and the bump proceeds, so the pre-check and the strict
/// advance share one orphan rule instead of 409ing on a dead attempt the
/// sweep has not reached yet.
#[cfg(test)]
pub async fn advance_desired_unless_in_flight(
    pool: &SqlitePool,
    target_id: &str,
    sha: &str,
    intent: TargetIntent,
    orphan: &OrphanRule<'_>,
) -> sqlx::Result<AdvanceOutcome> {
    let mut tx = ImmediateTx::begin(pool).await?;
    let outcome =
        advance_desired_inner(tx.conn(), target_id, sha, intent, Some(orphan), None).await;
    finish(tx, outcome).await
}

/// Strict upload advance with a pre-allocated attempt id and creation time.
/// The upload path needs the deployment id before it stages the tree so a
/// manifest `bindings.versionMetadata` can carry the exact deployment id Cello
/// serves; a coalesce still adopts the existing row. `created_at` is the same
/// RFC 3339 timestamp stamped on the row and the version metadata binding.
#[allow(clippy::too_many_arguments)]
pub async fn advance_desired_unless_in_flight_assigned(
    pool: &SqlitePool,
    target_id: &str,
    sha: &str,
    deployment_id: &str,
    created_at: &str,
    intent: TargetIntent,
    orphan: &OrphanRule<'_>,
) -> sqlx::Result<AdvanceOutcome> {
    let mut tx = ImmediateTx::begin(pool).await?;
    let outcome = advance_desired_inner(
        tx.conn(),
        target_id,
        sha,
        intent,
        Some(orphan),
        Some((deployment_id, created_at)),
    )
    .await;
    finish(tx, outcome).await
}

/// The orphan rule the strict advance shares with the 409 pre-check and the
/// sweep: budgets plus the caller's cancel-registry lookup (this module owns
/// no host handle).
pub struct OrphanRule<'a> {
    pub older_than_ms: i64,
    pub queued_older_than_ms: Option<i64>,
    pub has_token: &'a (dyn Fn(&str) -> bool + Send + Sync),
}

async fn advance_desired_inner(
    conn: &mut Conn<'_>,
    target_id: &str,
    sha: &str,
    intent: TargetIntent,
    strict_orphan: Option<&OrphanRule<'_>>,
    assigned: Option<(&str, &str)>,
) -> sqlx::Result<AdvanceOutcome> {
    let target: Option<DeploymentTarget> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TARGET_COLS} FROM deployment_target WHERE id = ?"
    )))
    .bind(target_id)
    .fetch_optional(&mut **conn)
    .await?;
    let target = target.ok_or(sqlx::Error::RowNotFound)?;
    if target.pinned_sha.as_deref() == Some(sha) {
        return Ok(AdvanceOutcome::RefusedPinned {
            pinned_sha: target.pinned_sha,
        });
    }
    let in_flight: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM target_deployment \
         WHERE target_id = ? AND sha = ? \
         AND status IN ('queued','building','checking','staging','migrating','activating') \
         LIMIT 1",
    )
    .bind(target_id)
    .bind(sha)
    .fetch_optional(&mut **conn)
    .await?;
    if in_flight.is_some() {
        return Ok(AdvanceOutcome::CoalescedSameSha {
            generation: target.current_generation,
        });
    }
    // Strict entry only: a *different* SHA already driving the target
    // refuses here, inside the bump transaction, so the pre-stage conflict
    // read and the advance cannot race. The same-SHA coalesce above still
    // wins first, so an idempotent retry replays the running attempt. Every
    // other in-flight row the orphan sweep would close (no live token, no
    // progress — the 409 pre-check spares exactly these) closes in this
    // same transaction and the bump below proceeds; a row still owned
    // refuses, naming the newest live one.
    if let Some(orphan) = strict_orphan {
        let others: Vec<TargetDeployment> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {DEPLOYMENT_COLS} FROM target_deployment \
             WHERE target_id = ? AND sha != ? \
             AND status IN ('queued','building','checking','staging','migrating','activating') \
             ORDER BY generation DESC, rowid DESC",
        )))
        .bind(target_id)
        .bind(sha)
        .fetch_all(&mut **conn)
        .await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut live: Option<TargetDeployment> = None;
        for row in others {
            let sweepable = orphan_eligible(
                &row,
                now_ms,
                orphan.older_than_ms,
                orphan.queued_older_than_ms,
            ) && !(orphan.has_token)(&row.id);
            if !sweepable {
                if live.is_none() {
                    live = Some(row);
                }
                continue;
            }
            sqlx::query(
                "UPDATE target_deployment SET status = 'failed', error = ?, updated_at = ? \
                 WHERE id = ? AND status IN \
                 ('queued','building','checking','staging','migrating','activating')",
            )
            .bind(
                "superseded by a newer upload: the previous attempt's run is gone \
                 (no live token, no progress for the stall budget); redeploy to retry",
            )
            .bind(now_iso())
            .bind(&row.id)
            .execute(&mut **conn)
            .await?;
        }
        if let Some(row) = live {
            return Ok(AdvanceOutcome::RefusedInFlight {
                deployment_id: row.id,
            });
        }
    }
    // A pin names the rejected tip (the SHA reconciliation must not
    // redeploy). A newly observed upstream SHA (`Deploy`) or an explicit
    // operator resume (`Resume`) supersedes the hold, so the pin clears as
    // the desired SHA moves. An operator rollback advances to an older SHA
    // while the rejected tip is still upstream: it must NOT clear the pin,
    // or the next reconcile pass would redeploy the rejected tip.
    let clear_pin = intent != TargetIntent::Rollback;
    let new_generation = target.current_generation + 1;
    let now = now_iso();
    if clear_pin {
        sqlx::query(
            "UPDATE deployment_target SET desired_sha = ?, current_generation = ?, \
             pinned_sha = NULL, pinned_reason = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(sha)
        .bind(new_generation)
        .bind(&now)
        .bind(target_id)
        .execute(&mut **conn)
        .await?;
    } else {
        sqlx::query(
            "UPDATE deployment_target SET desired_sha = ?, current_generation = ?, \
             updated_at = ? WHERE id = ?",
        )
        .bind(sha)
        .bind(new_generation)
        .bind(&now)
        .bind(target_id)
        .execute(&mut **conn)
        .await?;
    }
    sqlx::query(
        "UPDATE target_deployment SET status = 'superseded', updated_at = ? \
         WHERE target_id = ? AND status = 'queued' AND generation < ?",
    )
    .bind(&now)
    .bind(target_id)
    .bind(new_generation)
    .execute(&mut **conn)
    .await?;
    let deployment_id = assigned
        .map(|(id, _)| id.to_string())
        .unwrap_or_else(new_id);
    let created_at = assigned
        .map(|(_, created_at)| created_at.to_string())
        .unwrap_or_else(|| now.clone());
    sqlx::query(
        "INSERT INTO target_deployment \
         (id, target_id, generation, sha, intent, status, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'queued', ?, ?)",
    )
    .bind(&deployment_id)
    .bind(target_id)
    .bind(new_generation)
    .bind(sha)
    .bind(intent)
    .bind(&created_at)
    .bind(&now)
    .execute(&mut **conn)
    .await?;
    Ok(AdvanceOutcome::Advanced {
        generation: new_generation,
        deployment_id,
    })
}

/// What one guarded step write did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionOutcome {
    Applied,
    /// The target moved on (or the caller never held this generation): the
    /// row is untouched. The caller drops its result; nothing it computed
    /// reaches the publisher, which reads only committed state.
    RefusedStale {
        current_generation: i64,
    },
    /// The row already left every predecessor of `next`: history stays.
    RefusedState {
        current: TargetDeployStatus,
    },
}

impl TransitionOutcome {
    // REMAINDER (Delivery): outcome predicate for the activation publisher.
    #[allow(dead_code)]
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied)
    }
}

/// Record one pipeline step's completion. The caller passes the generation it
/// started under; anything behind the target's `current_generation` is
/// refused before the transition table is even consulted. A migration failure
/// lands here with `next = Failed`: the deployment row closes while the
/// target's `serving_sha` stays exactly where it was (old route, or NULL on
/// a first deploy — never the failed SHA).
pub async fn transition(
    pool: &SqlitePool,
    target_id: &str,
    deployment_id: &str,
    expected_generation: i64,
    next: TargetDeployStatus,
    error: Option<&str>,
) -> sqlx::Result<TransitionOutcome> {
    let mut tx = ImmediateTx::begin(pool).await?;
    let outcome = transition_inner(
        tx.conn(),
        target_id,
        deployment_id,
        expected_generation,
        next,
        error,
    )
    .await;
    finish(tx, outcome).await
}

async fn transition_inner(
    conn: &mut Conn<'_>,
    target_id: &str,
    deployment_id: &str,
    expected_generation: i64,
    next: TargetDeployStatus,
    error: Option<&str>,
) -> sqlx::Result<TransitionOutcome> {
    let current: Option<i64> =
        sqlx::query_scalar("SELECT current_generation FROM deployment_target WHERE id = ?")
            .bind(target_id)
            .fetch_optional(&mut **conn)
            .await?;
    let current = current.ok_or(sqlx::Error::RowNotFound)?;
    if expected_generation != current {
        return Ok(TransitionOutcome::RefusedStale {
            current_generation: current,
        });
    }
    let deployment: Option<TargetDeployment> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {DEPLOYMENT_COLS} FROM target_deployment WHERE id = ? AND target_id = ?"
    )))
    .bind(deployment_id)
    .bind(target_id)
    .fetch_optional(&mut **conn)
    .await?;
    let deployment = deployment.ok_or(sqlx::Error::RowNotFound)?;
    if deployment.generation != expected_generation {
        return Ok(TransitionOutcome::RefusedStale {
            current_generation: current,
        });
    }
    if !next.predecessors().contains(&deployment.status) {
        return Ok(TransitionOutcome::RefusedState {
            current: deployment.status,
        });
    }
    let predecessors: Vec<&str> = next.predecessors().iter().map(|s| s.as_str()).collect();
    let placeholders = predecessors
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let mut writer = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE target_deployment SET status = ?, error = ?, updated_at = ? \
         WHERE id = ? AND status IN ({placeholders})"
    )))
    .bind(next)
    .bind(error)
    .bind(now_iso())
    .bind(deployment_id);
    for predecessor in predecessors {
        writer = writer.bind(predecessor);
    }
    let updated = writer.execute(&mut **conn).await?.rows_affected();
    if updated != 1 {
        // Lost a race with another writer between the read and the update:
        // report the row as found, never overwrite the winner.
        let current_row: TargetDeployment = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {DEPLOYMENT_COLS} FROM target_deployment WHERE id = ?"
        )))
        .bind(deployment_id)
        .fetch_one(&mut **conn)
        .await?;
        return Ok(TransitionOutcome::RefusedState {
            current: current_row.status,
        });
    }
    Ok(TransitionOutcome::Applied)
}

/// What one fail-if-still-queued close did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailQueuedOutcome {
    /// The row was still `queued` at this generation: it now reads
    /// `Failed` with the given detail.
    Applied,
    /// The target moved on (stale generation) or the row left `queued`
    /// underneath the caller (adopted to `Building` by a concurrent
    /// fence entry, superseded, cancelled): no row changed.
    Ignored,
}

impl FailQueuedOutcome {
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied)
    }
}

/// Close one attempt as failed only while it is still `queued` at the
/// expected generation. Unlike [`transition`] — whose `Failed`
/// predecessors admit in-flight rows — this is the single-edge subset
/// `Queued → Failed`, so a driver verdict computed over a slow gate
/// (S3 listing, mirror reads) can never overwrite a row a concurrent
/// fence adoption already moved to `Building`: that run owns the
/// attempt and reports its own outcome.
pub async fn fail_if_queued(
    pool: &SqlitePool,
    target_id: &str,
    deployment_id: &str,
    expected_generation: i64,
    detail: &str,
) -> sqlx::Result<FailQueuedOutcome> {
    let mut tx = ImmediateTx::begin(pool).await?;
    let outcome = fail_if_queued_inner(
        tx.conn(),
        target_id,
        deployment_id,
        expected_generation,
        detail,
    )
    .await;
    finish(tx, outcome).await
}

async fn fail_if_queued_inner(
    conn: &mut Conn<'_>,
    target_id: &str,
    deployment_id: &str,
    expected_generation: i64,
    detail: &str,
) -> sqlx::Result<FailQueuedOutcome> {
    let current: Option<i64> =
        sqlx::query_scalar("SELECT current_generation FROM deployment_target WHERE id = ?")
            .bind(target_id)
            .fetch_optional(&mut **conn)
            .await?;
    if current != Some(expected_generation) {
        return Ok(FailQueuedOutcome::Ignored);
    }
    let updated = sqlx::query(
        "UPDATE target_deployment SET status = 'failed', error = ?, updated_at = ? \
         WHERE id = ? AND target_id = ? AND status = 'queued' AND generation = ?",
    )
    .bind(detail)
    .bind(now_iso())
    .bind(deployment_id)
    .bind(target_id)
    .bind(expected_generation)
    .execute(&mut **conn)
    .await?
    .rows_affected();
    Ok(if updated == 1 {
        FailQueuedOutcome::Applied
    } else {
        FailQueuedOutcome::Ignored
    })
}
/// Prefix of the detail the orphan sweep writes on a failed attempt, so boot
/// recovery can reselect sweep-failed attempts when a crash interrupted the
/// follow-up cleanup.
pub const ORPHANED_ATTEMPT_PREFIX: &str = "orphaned attempt:";

/// One orphaned attempt the sweep closed: the deployment and the target it
/// blocked, so the caller can log both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanSweep {
    pub deployment_id: String,
    pub target_id: String,
    pub deploy_id: Option<String>,
    pub error: String,
}

/// A `queued` attempt waits for the app claim behind a running deploy, and
/// the bundle it needs may itself arrive late: its sweep budget is twice the
/// stall budget, and never below the missing-bundle grace (a queued row is
/// just an app waiting its turn behind a long deploy, not a stuck one).
pub fn queued_orphan_budget_ms(stuck_ms: i64, missing_bundle_grace_s: u64) -> i64 {
    let grace_ms = missing_bundle_grace_s
        .saturating_mul(1000)
        .min(i64::MAX as u64) as i64;
    stuck_ms.saturating_mul(2).max(grace_ms)
}

/// Whether an in-flight row is old enough for the orphan sweep: any
/// non-`queued` stage past `older_than_ms` with no progress, `queued` past
/// `queued_older_than_ms` (see [`queued_orphan_budget_ms`]: the bounded wait
/// for the app's claim resolves itself). `None` spares `queued` rows
/// entirely: the boot sweep runs before the driver ticks, so a queued row is
/// a deploy the driver is about to claim, not an orphan. Pure, so the 409
/// gate and the sweep share one age rule.
pub fn orphan_eligible(
    row: &TargetDeployment,
    now_ms: i64,
    older_than_ms: i64,
    queued_older_than_ms: Option<i64>,
) -> bool {
    if !row.status.is_in_flight() {
        return false;
    }
    let limit_ms = match row.status {
        TargetDeployStatus::Queued => match queued_older_than_ms {
            Some(limit) => limit,
            None => return false,
        },
        _ => older_than_ms,
    };
    let Ok(updated) = chrono::DateTime::parse_from_rfc3339(&row.updated_at) else {
        return false;
    };
    now_ms.saturating_sub(updated.timestamp_millis()) > limit_ms
}

/// Close in-flight attempt rows no live run owns: no cancel token is
/// registered under the deployment id and the row has not moved for the
/// stall budget. A runner restart or crash leaves exactly these rows — the
/// legacy `fail_stuck_deploys` sweep only covers the old `deploy` table,
/// and the driver only picks up `queued` rows, so without this sweep every
/// later upload 409s on the dead attempt forever (and the operator's cancel
/// refuses it as in-flight). The close is one guarded status write per row:
/// a row another writer closed between the read and the update is left
/// alone. `has_token` is the caller's cancel-registry lookup (this module
/// owns no host handle); pass `None` for `queued_older_than_ms` at boot to
/// spare rows the driver is about to claim.
pub async fn sweep_orphaned_attempts(
    pool: &SqlitePool,
    older_than_ms: i64,
    queued_older_than_ms: Option<i64>,
    has_token: &(dyn Fn(&str) -> bool + Send + Sync),
) -> sqlx::Result<Vec<OrphanSweep>> {
    let rows: Vec<TargetDeployment> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {DEPLOYMENT_COLS} FROM target_deployment \
         WHERE status IN ('queued','building','checking','staging','migrating','activating') \
         ORDER BY updated_at ASC LIMIT 200"
    )))
    .fetch_all(pool)
    .await?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut closed = Vec::new();
    for row in rows {
        if !orphan_eligible(&row, now_ms, older_than_ms, queued_older_than_ms) {
            continue;
        }
        if has_token(&row.id) {
            continue;
        }
        let detail = format!(
            "{ORPHANED_ATTEMPT_PREFIX} no live run owns this deployment \
             (the runner restarted or the driving run died without closing it); \
             redeploy to retry"
        );
        let written = sqlx::query(
            "UPDATE target_deployment SET status = 'failed', error = ?, updated_at = ? \
             WHERE id = ? AND status IN \
             ('queued','building','checking','staging','migrating','activating')",
        )
        .bind(&detail)
        .bind(now_iso())
        .bind(&row.id)
        .execute(pool)
        .await?
        .rows_affected();
        if written == 1 {
            closed.push(OrphanSweep {
                deployment_id: row.id,
                target_id: row.target_id,
                deploy_id: row.deploy_id,
                error: detail.clone(),
            });
        }
    }
    Ok(closed)
}

/// Attempts a previous boot's orphan sweep already closed as failed. The
/// sweep only selects in-flight rows, so a crash between its commit and the
/// linked-row/event cleanup would otherwise never be retried; selecting them
/// by the sweep's own error prefix lets the next boot finish idempotently.
pub async fn failed_orphan_attempts(pool: &SqlitePool) -> sqlx::Result<Vec<OrphanSweep>> {
    let rows: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, target_id, deploy_id, error FROM target_deployment \
         WHERE status = 'failed' AND error LIKE ? \
         ORDER BY updated_at DESC LIMIT 200",
    )
    .bind(format!("{ORPHANED_ATTEMPT_PREFIX}%"))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(deployment_id, target_id, deploy_id, error)| OrphanSweep {
            deployment_id,
            target_id,
            deploy_id,
            error: error.unwrap_or_else(|| format!("{ORPHANED_ATTEMPT_PREFIX} redeploy to retry")),
        })
        .collect())
}

/// A persisted diverted-deploy route hold: the boot sweep must re-hold the
/// route and reactivate the pins, and a later divert inherits the pins
/// instead of capturing the current (possibly failed) pointer. A row
/// survives until a successful publish clears it, so a surviving row is
/// always the last good pins — never a stale marker.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct DivertHold {
    pub hold_key: String,
    pub app_id: String,
    pub environment_id: Option<String>,
    pub pins_json: String,
    pub primary_script: String,
}

/// The persisted hold one held target carries, if any: a divert starting
/// while a row exists inherits its pins (the last good generation) instead
/// of capturing the current pointer and overwriting the row.
pub async fn get_divert_hold(
    pool: &SqlitePool,
    hold_key: &str,
) -> sqlx::Result<Option<DivertHold>> {
    sqlx::query_as(sqlx::AssertSqlSafe(
        "SELECT hold_key, app_id, environment_id, pins_json, primary_script \
         FROM divert_hold WHERE hold_key = ?",
    ))
    .bind(hold_key)
    .fetch_optional(pool)
    .await
}

/// Persist a diverted flip's route hold alongside its captured pins: every
/// successful publish (and every completed abort restore) deletes the row,
/// so one surviving means the last good pins are still unpublished — the
/// process died mid-divert, or a restore failed closed. Only a divert that
/// created the row records here; a divert inheriting a row leaves it
/// untouched.
pub async fn record_divert_hold(
    pool: &SqlitePool,
    hold_key: &str,
    app_id: &str,
    environment_id: Option<&str>,
    pins_json: &str,
    primary_script: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO divert_hold (hold_key, app_id, environment_id, pins_json, primary_script, created_at) \
         VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT (hold_key) DO UPDATE SET pins_json = excluded.pins_json, \
         primary_script = excluded.primary_script, created_at = excluded.created_at",
    )
    .bind(hold_key)
    .bind(app_id)
    .bind(environment_id)
    .bind(pins_json)
    .bind(primary_script)
    .bind(now_iso())
    .execute(pool)
    .await?;
    Ok(())
}

/// Delete a diverted flip's persisted hold: a successful publish and a
/// completed abort restore call this, so a surviving row always means the
/// last good pins are still unpublished. Idempotent.
pub async fn clear_divert_hold(pool: &SqlitePool, hold_key: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM divert_hold WHERE hold_key = ?")
        .bind(hold_key)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete every persisted hold one environment owns: called from
/// `db::delete_environment_row` with the row. Skips bare pools that never
/// created the table instead of failing.
pub async fn clear_divert_holds_for_environment(
    conn: &mut sqlx::SqliteConnection,
    environment_id: &str,
) -> sqlx::Result<()> {
    if !side_table_exists(&mut *conn, "divert_hold").await? {
        return Ok(());
    }
    sqlx::query("DELETE FROM divert_hold WHERE environment_id = ?")
        .bind(environment_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Every persisted hold: the boot sweep reactivates each row's pins and
/// re-holds its route on failure.
pub async fn list_divert_holds(pool: &SqlitePool) -> sqlx::Result<Vec<DivertHold>> {
    sqlx::query_as(sqlx::AssertSqlSafe(
        "SELECT hold_key, app_id, environment_id, pins_json, primary_script \
         FROM divert_hold ORDER BY created_at ASC",
    ))
    .fetch_all(pool)
    .await
}
/// One worker-side migration attempt the runner drove: the `migatt_…` id it
/// minted plus the deployment id it sent alongside (the worker stores both
/// in its `_void_migration_attempts`).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct VoidMigrationAttempt {
    pub attempt_id: String,
    pub deployment_id: String,
}

/// Record a driven migration attempt: a later deploy uses this to prove a
/// `migration already in progress` holder is dead (its deployment closed)
/// before releasing its D1-side lock. Idempotent: a retried drive
/// overwrites. Best-effort prunes the table to the newest
/// [`VOID_MIGRATION_ATTEMPTS_PER_APP`] rows per app after every record, so
/// the one-row-per-migrate growth stays bounded.
pub async fn record_void_migration_attempt(
    pool: &SqlitePool,
    attempt_id: &str,
    deployment_id: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO void_migration_attempt (attempt_id, deployment_id, created_at) \
         VALUES (?, ?, ?) \
         ON CONFLICT (attempt_id) DO UPDATE SET deployment_id = excluded.deployment_id",
    )
    .bind(attempt_id)
    .bind(deployment_id)
    .bind(now_iso())
    .execute(pool)
    .await?;
    let _ = prune_void_migration_attempts(pool, VOID_MIGRATION_ATTEMPTS_PER_APP).await;
    Ok(())
}
/// Whether an optional side table exists on this connection: bare pools
/// (tests that connect without the targets schema) have no rows to clean,
/// so app deletes skip tables that were never created instead of failing.
/// Production boot always applies the schema first, so the tables exist
/// wherever a real delete can run.
async fn side_table_exists(conn: &mut sqlx::SqliteConnection, table: &str) -> sqlx::Result<bool> {
    let found: Option<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?")
            .bind(table)
            .fetch_optional(conn)
            .await?;
    Ok(found.is_some())
}

/// Rows kept per owning app by [`prune_void_migration_attempts`]: one row per
/// migrate means a busy app writes one row per deploy, so twenty is far past
/// any live recovery window (recovery only ever names the current holder).
pub const VOID_MIGRATION_ATTEMPTS_PER_APP: i64 = 20;

/// The app a recorded attempt belongs to: its deployment id through the
/// unified target rows, else through the legacy `deploy` table, else
/// unresolvable (a tip deploy whose row write failed carries its sha, which
/// matches no row until the deployment closes).
async fn void_migration_attempt_owner(
    pool: &SqlitePool,
    deployment_id: &str,
) -> sqlx::Result<Option<String>> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT t.app_id FROM target_deployment td \
         JOIN deployment_target t ON t.id = td.target_id \
         WHERE td.id = ? LIMIT 1",
    )
    .bind(deployment_id)
    .fetch_optional(pool)
    .await?;
    if owner.is_some() {
        return Ok(owner);
    }
    sqlx::query_scalar("SELECT app_id FROM deploy WHERE id = ? LIMIT 1")
        .bind(deployment_id)
        .fetch_optional(pool)
        .await
}

/// Delete every recorded attempt past the newest `keep_per_app` per owning
/// app (unresolvable sha-fallback rows group together). Returns rows
/// removed. Runs best-effort after every record, so the table cannot grow
/// without bound; app deletes remove their rows outright (see
/// [`delete_app_attempt_rows_for`] — called from `db::delete_app`).
pub async fn prune_void_migration_attempts(
    pool: &SqlitePool,
    keep_per_app: i64,
) -> sqlx::Result<u64> {
    let removed = sqlx::query(
        "DELETE FROM void_migration_attempt WHERE attempt_id IN ( \
           SELECT attempt_id FROM ( \
             SELECT vma.attempt_id, \
                    ROW_NUMBER() OVER ( \
                      PARTITION BY COALESCE(t.app_id, d.app_id, '') \
                      ORDER BY vma.created_at DESC, vma.rowid DESC) AS rn \
             FROM void_migration_attempt vma \
             LEFT JOIN target_deployment td ON td.id = vma.deployment_id \
             LEFT JOIN deployment_target t ON t.id = td.target_id \
             LEFT JOIN deploy d ON d.id = vma.deployment_id \
           ) WHERE rn > ? \
         )",
    )
    .bind(keep_per_app)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(removed)
}

/// Delete every recorded attempt (and divert hold) one app owns: called from
/// `db::delete_app` inside its delete transaction, before the app row (and
/// its cascading targets) goes away — afterwards the deployment ids no
/// longer resolve to this app. Best-effort from the caller's view would
/// strand rows; this returns the error so the delete fails instead.
pub async fn delete_app_attempt_rows_for(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    app_id: &str,
) -> sqlx::Result<()> {
    if !side_table_exists(tx, "divert_hold").await? {
        return Ok(());
    }
    sqlx::query("DELETE FROM divert_hold WHERE app_id = ?")
        .bind(app_id)
        .execute(&mut **tx)
        .await?;
    if !side_table_exists(tx, "void_migration_attempt").await? {
        return Ok(());
    }
    sqlx::query(
        "DELETE FROM void_migration_attempt WHERE deployment_id IN ( \
           SELECT td.id FROM target_deployment td \
           JOIN deployment_target t ON t.id = td.target_id \
           WHERE t.app_id = ? \
         ) OR deployment_id IN (SELECT id FROM deploy WHERE app_id = ?)",
    )
    .bind(app_id)
    .bind(app_id)
    .execute(&mut **tx)
    .await?;
    if side_table_exists(tx, "target_migration_done").await? {
        sqlx::query("DELETE FROM target_migration_done WHERE app_id = ?")
            .bind(app_id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// The deployment that drove one worker-side attempt for this app, if the
/// runner drove it for this app: an unknown id is never ours to release,
/// and neither is another app's attempt (the holder id rides in a
/// tenant-controlled worker error, so a forged holder naming a sibling
/// app's attempt must not release that app's lock). A deployment id that
/// resolves to another app's row vetoes; one that resolves to nothing (a
/// tip deploy whose row write failed carries its sha) keeps the old
/// behaviour — the closure check below stays app-scoped.
pub async fn find_void_migration_attempt(
    pool: &SqlitePool,
    attempt_id: &str,
    app_id: &str,
) -> sqlx::Result<Option<VoidMigrationAttempt>> {
    let mapping: Option<VoidMigrationAttempt> = sqlx::query_as(sqlx::AssertSqlSafe(
        "SELECT attempt_id, deployment_id FROM void_migration_attempt WHERE attempt_id = ?",
    ))
    .bind(attempt_id)
    .fetch_optional(pool)
    .await?;
    let Some(mapping) = mapping else {
        return Ok(None);
    };
    match void_migration_attempt_owner(pool, &mapping.deployment_id).await? {
        Some(owner) if owner != app_id => Ok(None),
        _ => Ok(Some(mapping)),
    }
}

/// Whether app migrations for this target tree already completed. Scoped by
/// app + environment (production is `None`) + SHA, so every retry or later
/// generation of the same deploy tree can skip re-running them.
pub async fn migration_done(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: Option<&str>,
    sha: &str,
) -> sqlx::Result<bool> {
    let exists: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'target_migration_done'",
    )
    .fetch_optional(pool)
    .await?;
    if exists.is_none() {
        return Ok(false);
    }
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM target_migration_done \
         WHERE app_id = ? AND environment_id = ? AND sha = ? LIMIT 1",
    )
    .bind(app_id)
    .bind(environment_id.unwrap_or(""))
    .bind(sha)
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

/// Persist that app migrations completed for one target tree. First writer
/// wins: a retry of the same tree records the same fact harmlessly.
pub async fn record_migration_done(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: Option<&str>,
    sha: &str,
    deployment_id: &str,
) -> sqlx::Result<()> {
    let exists: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'target_migration_done'",
    )
    .fetch_optional(pool)
    .await?;
    if exists.is_none() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO target_migration_done \
         (app_id, environment_id, sha, deployment_id, completed_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(app_id, environment_id, sha) DO NOTHING",
    )
    .bind(app_id)
    .bind(environment_id.unwrap_or(""))
    .bind(sha)
    .bind(deployment_id)
    .bind(now_iso())
    .execute(pool)
    .await?;
    Ok(())
}

/// Record the Wrangler config a diverted flip's migrated generation serves
/// alongside clearing its persisted hold, in one transaction: separate
/// writes let a crash land between them, and the boot sweep would then
/// reactivate the old pins while the row already names the new config — the
/// next deploy would take the staged path and invoke against a node that
/// never bound the database. Callers pass the hold key they persisted
/// before the activate; deleting a missing row is a no-op.
pub async fn record_deployed_config_and_clear_hold(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: Option<&str>,
    config: Option<&str>,
    hold_key: &str,
) -> sqlx::Result<()> {
    let mut tx = ImmediateTx::begin(pool).await?;
    let outcome = async {
        let conn = tx.conn();
        match environment_id {
            Some(env_id) => {
                sqlx::query(
                    "UPDATE environment SET deployed_config = ?, updated_at = ? WHERE id = ?",
                )
                .bind(config)
                .bind(now_iso())
                .bind(env_id)
                .execute(&mut **conn)
                .await?;
            }
            None => {
                sqlx::query("UPDATE app SET deployed_config = ? WHERE id = ?")
                    .bind(config)
                    .bind(app_id)
                    .execute(&mut **conn)
                    .await?;
            }
        }
        sqlx::query("DELETE FROM divert_hold WHERE hold_key = ?")
            .bind(hold_key)
            .execute(&mut **conn)
            .await?;
        Ok::<_, sqlx::Error>(())
    }
    .await;
    finish(tx, outcome).await
}

/// Force-close one attempt as `Cancelled` after its stop already tripped the
/// run's token: the guarded [`transition`] refused as stale (a newer
/// generation won the target between the trip and the write), but the trip
/// itself took effect — the run cannot activate past its commit point, so
/// answering 409 "already completed" would lie. No generation fence: the
/// token trip is the authority (a committed run trips as `Committed`, never
/// reaching this writer). Only a still in-flight row moves; anything the
/// pipeline already closed keeps its story.
pub async fn force_cancel_attempt(
    pool: &SqlitePool,
    deployment_id: &str,
    detail: &str,
) -> sqlx::Result<bool> {
    let written = sqlx::query(
        "UPDATE target_deployment SET status = 'cancelled', error = ?, updated_at = ? \
         WHERE id = ? AND status IN \
         ('queued','building','checking','staging','migrating','cancelled')",
    )
    .bind(detail)
    .bind(now_iso())
    .bind(deployment_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(written == 1)
}

/// What one route-flip attempt did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationOutcome {
    /// `serving_sha` / `serving_deployment_id` now name `sha`, and the
    /// previously serving row (if any) is `Superseded` — one transaction.
    /// The single publisher picks this up from [`routable_state`].
    Applied {
        sha: String,
    },
    /// Stale generation or a row that already left `Activating`: no row
    /// changed, so the publisher's next [`routable_state`] read is
    /// unaffected.
    RefusedStale {
        current_generation: i64,
    },
    RefusedState {
        current: TargetDeployStatus,
    },
    /// The row is already serving, but the caller supplied a different
    /// exact-config fingerprint than the one committed with the serving
    /// flip. The committed binding is never rewritten by a replay.
    RefusedConfigMismatch,
}

impl ActivationOutcome {
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }
}

/// Flip the route to a deployment that finished `Migrating`. Generation and
/// row state are re-checked inside the transaction, and the previous serving
/// row is superseded in the same commit, so two racing activations cannot
/// both read "current".
///
/// `activated_config_fingerprint` is the fingerprint of the exact effective
/// config this build activated, sourced from trusted deploy data. It is
/// written in the same UPDATE that flips the row to `serving`; `None` is a
/// legacy/unproven activation and never proves a manifest association.
pub async fn try_activate(
    pool: &SqlitePool,
    target_id: &str,
    deployment_id: &str,
    expected_generation: i64,
    activated_config_fingerprint: Option<&str>,
) -> sqlx::Result<ActivationOutcome> {
    let mut tx = ImmediateTx::begin(pool).await?;
    let outcome = try_activate_inner(
        tx.conn(),
        target_id,
        deployment_id,
        expected_generation,
        activated_config_fingerprint,
    )
    .await;
    finish(tx, outcome).await
}

/// Flip the route to a deployment that finished `Migrating`. Generation and
/// row state are re-checked inside the transaction, and the previous serving
/// row is superseded in the same commit, so two racing activations cannot
/// both read "current". The serving pointer persisted here is the desired
/// edge state: the single publisher reads [`routable_state`] and enforces
/// the generation at push time — a `Refused` outcome changes no committed
/// state, so there is nothing for the publisher to pick up.
async fn try_activate_inner(
    conn: &mut Conn<'_>,
    target_id: &str,
    deployment_id: &str,
    expected_generation: i64,
    activated_config_fingerprint: Option<&str>,
) -> sqlx::Result<ActivationOutcome> {
    let target: Option<DeploymentTarget> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TARGET_COLS} FROM deployment_target WHERE id = ?"
    )))
    .bind(target_id)
    .fetch_optional(&mut **conn)
    .await?;
    let target = target.ok_or(sqlx::Error::RowNotFound)?;
    if expected_generation != target.current_generation {
        return Ok(ActivationOutcome::RefusedStale {
            current_generation: target.current_generation,
        });
    }
    let deployment: Option<TargetDeployment> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {DEPLOYMENT_COLS} FROM target_deployment WHERE id = ? AND target_id = ?"
    )))
    .bind(deployment_id)
    .bind(target_id)
    .fetch_optional(&mut **conn)
    .await?;
    let deployment = deployment.ok_or(sqlx::Error::RowNotFound)?;
    if deployment.generation != expected_generation {
        return Ok(ActivationOutcome::RefusedStale {
            current_generation: target.current_generation,
        });
    }
    if deployment.status == TargetDeployStatus::Serving
        && target.serving_deployment_id.as_deref() == Some(deployment_id)
    {
        // Retry after a publish crash: the pointer already names this row.
        // A replay may only succeed with the same committed fingerprint; a
        // different config can never overwrite the serving binding.
        if deployment.activated_config_fingerprint.as_deref() != activated_config_fingerprint {
            return Ok(ActivationOutcome::RefusedConfigMismatch);
        }
        return Ok(ActivationOutcome::Applied {
            sha: deployment.sha,
        });
    }
    if deployment.status != TargetDeployStatus::Activating {
        return Ok(ActivationOutcome::RefusedState {
            current: deployment.status,
        });
    }
    let now = now_iso();
    sqlx::query(
        "UPDATE target_deployment SET status = 'superseded', updated_at = ? \
         WHERE target_id = ? AND status = 'serving' AND id != ?",
    )
    .bind(&now)
    .bind(target_id)
    .bind(deployment_id)
    .execute(&mut **conn)
    .await?;
    let flipped = sqlx::query(
        "UPDATE target_deployment SET status = 'serving', activated_config_fingerprint = ?, \
         updated_at = ? WHERE id = ? AND status = 'activating'",
    )
    .bind(activated_config_fingerprint)
    .bind(&now)
    .bind(deployment_id)
    .execute(&mut **conn)
    .await?
    .rows_affected();
    if flipped != 1 {
        let current_row: TargetDeployment = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {DEPLOYMENT_COLS} FROM target_deployment WHERE id = ?"
        )))
        .bind(deployment_id)
        .fetch_one(&mut **conn)
        .await?;
        return Ok(ActivationOutcome::RefusedState {
            current: current_row.status,
        });
    }
    sqlx::query(
        "UPDATE deployment_target SET serving_sha = ?, serving_deployment_id = ?, updated_at = ? \
         WHERE id = ?",
    )
    .bind(&deployment.sha)
    .bind(deployment_id)
    .bind(&now)
    .bind(target_id)
    .execute(&mut **conn)
    .await?;
    // The served marker: this attempt served traffic from here, even after
    // a later activation supersedes its row. The list endpoint tells a
    // rollback candidate that served from one that never did. `OR IGNORE`
    // keeps a retried activation (the pointer already named this row above)
    // from failing on the primary key.
    sqlx::query("INSERT OR IGNORE INTO deployment_served (deployment_id, served_at) VALUES (?, ?)")
        .bind(deployment_id)
        .bind(&now)
        .execute(&mut **conn)
        .await?;
    Ok(ActivationOutcome::Applied {
        sha: deployment.sha,
    })
}

/// Which of `deployment_ids` ever served traffic (their `try_activate`
/// applied, even if a later activation superseded them since). The list
/// endpoint maps a served `Superseded` row to the stock CLI's `live` word —
/// it stays a rollback candidate — while one that never served reads
/// `canceled`: its run was replaced before it ever drove traffic.
pub async fn served_deployments(
    pool: &SqlitePool,
    deployment_ids: &[String],
) -> sqlx::Result<std::collections::HashSet<String>> {
    let mut out = std::collections::HashSet::new();
    if deployment_ids.is_empty() {
        return Ok(out);
    }
    let mut qb = sqlx::QueryBuilder::new(
        "SELECT deployment_id FROM deployment_served WHERE deployment_id IN (",
    );
    let mut ids = qb.separated(", ");
    for id in deployment_ids {
        ids.push_bind(id);
    }
    ids.push_unseparated(")");
    for (id,) in qb.build_query_as::<(String,)>().fetch_all(pool).await? {
        out.insert(id);
    }
    Ok(out)
}

/// The committed serving state the single edge publisher reads. `serving_sha`
/// names the SHA to route; `serving_generation` is the generation that put
/// it there, so the publisher can refuse to push anything behind what the
/// edge already serves — the generation is enforced at push time, never by a
/// deployment-captured closure (a closure committed at generation N could
/// otherwise push after generation N+1 already activated).
#[derive(Debug, Clone, PartialEq, Eq)]
// REMAINDER (Delivery): the edge publisher's read handoff; owned by the
// activation-publisher wiring.
#[allow(dead_code)]
pub struct RoutableState {
    pub target_id: String,
    pub current_generation: i64,
    pub serving_sha: Option<String>,
    pub serving_deployment_id: Option<String>,
    pub serving_generation: Option<i64>,
}

/// Read the target's committed serving pointer plus the generation that
/// produced it, in one query. This is the only handoff to route
/// publication: the existing single publisher (owning `host/edge_table`)
/// polls or subscribes to this and pushes exactly what it names — or
/// serializes its push with these target transitions. A `Refused`
/// activation or transition changes no row here, so there is nothing for
/// the publisher to pick up.
// REMAINDER (Delivery): the edge publisher's read handoff; owned by the
// activation-publisher wiring.
#[allow(dead_code)]
pub async fn routable_state(
    pool: &SqlitePool,
    target_id: &str,
) -> sqlx::Result<Option<RoutableState>> {
    type RoutableRow = (i64, Option<String>, Option<String>, Option<i64>);
    let row: Option<RoutableRow> = sqlx::query_as(
        "SELECT t.current_generation, t.serving_sha, t.serving_deployment_id, d.generation \
         FROM deployment_target t LEFT JOIN target_deployment d \
         ON d.id = t.serving_deployment_id \
         WHERE t.id = ?",
    )
    .bind(target_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(current_generation, serving_sha, serving_deployment_id, serving_generation)| {
            RoutableState {
                target_id: target_id.to_string(),
                current_generation,
                serving_sha,
                serving_deployment_id,
                serving_generation,
            }
        },
    ))
}

/// What one operator pin did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinRecord {
    /// A live serving row was closed to `Stopped` alongside the pin (the
    /// host adapter must unroute on this signal; this module flips no edge
    /// itself).
    pub stopped_serving: bool,
}

/// Record an operator stop or rollback: pin the rejected tip and close the
/// serving row, atomically. Reconciliation must not redeploy `sha` until
/// [`resume_target`] or a newer upstream SHA.
pub async fn record_pin(
    pool: &SqlitePool,
    target_id: &str,
    reason: PinReason,
    sha: &str,
) -> sqlx::Result<PinRecord> {
    let mut tx = ImmediateTx::begin(pool).await?;
    let outcome = record_pin_inner(tx.conn(), target_id, reason, sha).await;
    finish(tx, outcome).await
}

async fn record_pin_inner(
    conn: &mut Conn<'_>,
    target_id: &str,
    reason: PinReason,
    sha: &str,
) -> sqlx::Result<PinRecord> {
    let now = now_iso();
    let pinned = sqlx::query(
        "UPDATE deployment_target SET pinned_sha = ?, pinned_reason = ?, updated_at = ? \
         WHERE id = ?",
    )
    .bind(sha)
    .bind(reason)
    .bind(&now)
    .bind(target_id)
    .execute(&mut **conn)
    .await?
    .rows_affected();
    if pinned != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    let stopped = sqlx::query(
        "UPDATE target_deployment SET status = 'stopped', updated_at = ? \
         WHERE target_id = ? AND status = 'serving'",
    )
    .bind(&now)
    .bind(target_id)
    .execute(&mut **conn)
    .await?
    .rows_affected();
    Ok(PinRecord {
        stopped_serving: stopped > 0,
    })
}

/// the pinned SHA again; without this (and without a newer upstream SHA) the
/// pinned tip stays refused.
// REMAINDER (Delivery): operator-resume path; owned by the reconciler-loop
// wiring (resume clears the pin the loop otherwise enforces).
#[allow(dead_code)]
pub async fn resume_target(pool: &SqlitePool, target_id: &str) -> sqlx::Result<bool> {
    let updated = sqlx::query(
        "UPDATE deployment_target SET pinned_sha = NULL, pinned_reason = NULL, updated_at = ? \
         WHERE id = ? AND pinned_sha IS NOT NULL",
    )
    .bind(now_iso())
    .bind(target_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated == 1)
}
/// Delete one target, its attempts, and the target-scoped grants naming it.
/// Preview teardown only: the caller owns the ordering (fleet/env teardown
/// first, row delete last) and the auth. One transaction: a torn-down
/// target never comes back with live grants, and revoked grants never
/// outlive a target that survived. Returns whether a target row was removed;
/// target ids are never reused, so a revoked grant cannot alias a future row.
pub async fn delete_target(pool: &SqlitePool, target_id: &str) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM target_deployment WHERE target_id = ?")
        .bind(target_id)
        .execute(&mut *tx)
        .await?;
    let removed = sqlx::query("DELETE FROM deployment_target WHERE id = ?")
        .bind(target_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let scoped: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM grant WHERE resource_type = 'target' AND target_id = ? \
         AND revoked_at IS NULL",
    )
    .bind(target_id)
    .fetch_all(&mut *tx)
    .await?;
    for (id,) in &scoped {
        crate::authority::grants::revoke_grant(&mut *tx, id).await?;
    }
    tx.commit().await?;
    Ok(removed == 1)
}

#[cfg(test)]
mod tests {
    use super::super::status::{TargetDeployStatus, TargetIntent};
    use super::*;

    async fn memory_pool() -> SqlitePool {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("connect");
        apply_schema(&pool).await.expect("targets schema");
        pool
    }

    async fn seed_app(pool: &SqlitePool, id: &str) {
        let cfg = crate::config::config_for_tests();
        sqlx::query(
            "INSERT INTO app (id, slug, name, user_id, status, subdomain, git_prefix, fleet_bucket, \
             listen_port, internal_port, desired_state, created_at, updated_at) \
             VALUES (?, ?, ?, 'local', 'running', ?, ?, ?, 30000, 30001, 'running', \
             '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .bind(format!("{id}.{}", cfg.base_domain))
        .bind(format!("git/{id}/"))
        .bind(format!("s3://{}/fleets/{id}", cfg.s3_bucket))
        .execute(pool)
        .await
        .expect("seed app");
    }

    async fn drive_to_activating(
        pool: &SqlitePool,
        target_id: &str,
        deployment_id: &str,
        generation: i64,
    ) {
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
        ] {
            let outcome = transition(pool, target_id, deployment_id, generation, next, None)
                .await
                .expect("step");
            assert_eq!(outcome, TransitionOutcome::Applied, "{next:?} must apply");
        }
    }

    /// One production target per app, one row per preview ref: concurrent
    /// ensures converge, and a production row can never share its ref.
    #[tokio::test]
    async fn targets_are_unique_per_scope() {
        let pool = memory_pool().await;
        seed_app(&pool, "scope").await;
        let first = ensure_production_target(&pool, "scope")
            .await
            .expect("prod");
        let second = ensure_production_target(&pool, "scope")
            .await
            .expect("prod again");
        assert_eq!(
            first.id, second.id,
            "production ensure converges on one row"
        );
        let preview = ensure_preview_target(&pool, "scope", "refs/heads/feature")
            .await
            .expect("preview");
        assert_ne!(preview.id, first.id);
        let preview_again = ensure_preview_target(&pool, "scope", "refs/heads/feature")
            .await
            .expect("preview again");
        assert_eq!(preview.id, preview_again.id);
        let other = ensure_preview_target(&pool, "scope", "refs/heads/other")
            .await
            .expect("other ref");
        assert_ne!(other.id, preview.id);
    }

    /// `desired_sha` moves on advance; `serving_sha` moves only on guarded
    /// activation. Between the two the columns name different SHAs.
    #[tokio::test]
    async fn desired_and_serving_stay_distinct_until_activation() {
        let pool = memory_pool().await;
        seed_app(&pool, "distinct").await;
        let target = ensure_production_target(&pool, "distinct")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance")
        else {
            panic!("first advance must allocate a generation");
        };
        let mid = get_target(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(mid.desired_sha.as_deref(), Some("aaa"));
        assert_eq!(mid.serving_sha, None, "nothing serves before activation");
        drive_to_activating(&pool, &target.id, &deployment_id, generation).await;
        let outcome = try_activate(&pool, &target.id, &deployment_id, generation, None)
            .await
            .expect("activate");
        assert_eq!(
            outcome,
            ActivationOutcome::Applied {
                sha: "aaa".to_string()
            }
        );
        let AdvanceOutcome::Advanced {
            generation: next_generation,
            ..
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Deploy)
            .await
            .expect("advance bbb")
        else {
            panic!("newer SHA must allocate a generation");
        };
        assert_eq!(next_generation, generation + 1);
        let held = get_target(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(held.desired_sha.as_deref(), Some("bbb"));
        assert_eq!(
            held.serving_sha.as_deref(),
            Some("aaa"),
            "the old route serves until the new SHA activates"
        );
    }

    /// A stale generation cannot complete a step or flip the route: the
    /// refusal changes no committed state, so the single publisher reading
    /// [`routable_state`] still sees the previous generation — and only a
    /// fresh activation moves it.
    #[tokio::test]
    async fn stale_generation_leaves_committed_state_untouched() {
        let pool = memory_pool().await;
        seed_app(&pool, "stale").await;
        let target = ensure_production_target(&pool, "stale")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced {
            generation: old_generation,
            deployment_id: old_id,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        let AdvanceOutcome::Advanced {
            generation: new_generation,
            deployment_id: new_id,
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Deploy)
            .await
            .expect("advance bbb")
        else {
            panic!("newer SHA must allocate");
        };
        assert_eq!(new_generation, old_generation + 1);
        let stale_step = transition(
            &pool,
            &target.id,
            &old_id,
            old_generation,
            TargetDeployStatus::Building,
            None,
        )
        .await
        .expect("stale step");
        assert_eq!(
            stale_step,
            TransitionOutcome::RefusedStale {
                current_generation: new_generation
            }
        );
        let stale_row = get_deployment(&pool, &old_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(
            stale_row.status,
            TargetDeployStatus::Superseded,
            "the newer advance already coalesced the old queued row"
        );
        // The stale activation is refused and persists nothing: the
        // publisher's read still names no serving SHA at generation 2.
        let outcome = try_activate(&pool, &target.id, &old_id, old_generation, None)
            .await
            .expect("stale activate");
        assert!(matches!(outcome, ActivationOutcome::RefusedStale { .. }));
        let before = routable_state(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(before.serving_sha, None);
        assert_eq!(before.current_generation, new_generation);
        // The current generation activates, and the committed state — the
        // only thing the publisher reads — moves exactly once, to it.
        drive_to_activating(&pool, &target.id, &new_id, new_generation).await;
        assert!(
            try_activate(&pool, &target.id, &new_id, new_generation, None)
                .await
                .expect("activate")
                .is_applied()
        );
        let after = routable_state(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(after.serving_sha.as_deref(), Some("bbb"));
        assert_eq!(after.serving_generation, Some(new_generation));
        assert_eq!(
            after.serving_deployment_id.as_deref(),
            Some(new_id.as_str())
        );
    }

    /// The activation fingerprint is committed with the serving flip; a
    /// replay may repeat it, a different config cannot overwrite it, and a
    /// stale, cancelled or rollback attempt that never wins leaves the
    /// serving binding untouched.
    #[tokio::test]
    async fn activation_fingerprint_is_atomic_and_never_rewritten() {
        let pool = memory_pool().await;
        seed_app(&pool, "fingerprint").await;
        let target = ensure_production_target(&pool, "fingerprint")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        drive_to_activating(&pool, &target.id, &deployment_id, generation).await;
        let fingerprint = crate::config_fingerprint::activated_config_fingerprint(Some(
            r#"{"d1_databases":[{"binding":"DB","database_name":"aaa"}]}"#,
        ));
        assert!(try_activate(
            &pool,
            &target.id,
            &deployment_id,
            generation,
            Some(&fingerprint)
        )
        .await
        .expect("activate")
        .is_applied());
        let serving = get_deployment(&pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(
            serving.activated_config_fingerprint.as_deref(),
            Some(fingerprint.as_str())
        );

        // A replay of the same activation is idempotent; a different exact
        // config is refused and the committed fingerprint stays.
        assert!(try_activate(
            &pool,
            &target.id,
            &deployment_id,
            generation,
            Some(&fingerprint)
        )
        .await
        .expect("replay")
        .is_applied());
        let other = crate::config_fingerprint::activated_config_fingerprint(Some(
            r#"{"d1_databases":[{"binding":"DB","database_name":"other"}]}"#,
        ));
        assert_eq!(
            try_activate(&pool, &target.id, &deployment_id, generation, Some(&other))
                .await
                .expect("mismatched replay"),
            ActivationOutcome::RefusedConfigMismatch
        );
        let still = get_deployment(&pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(
            still.activated_config_fingerprint.as_deref(),
            Some(fingerprint.as_str())
        );

        // A stale newer attempt: target moved on, this generation never
        // flips the pointer or the fingerprint.
        let AdvanceOutcome::Advanced {
            deployment_id: stale_id,
            ..
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Deploy)
            .await
            .expect("advance bbb")
        else {
            panic!("second advance must allocate");
        };
        let stale = try_activate(&pool, &target.id, &stale_id, generation, Some(&other))
            .await
            .expect("stale activation");
        assert!(matches!(stale, ActivationOutcome::RefusedStale { .. }));

        // A cancelled rollback attempt at the current generation is refused
        // by state before it can touch the serving binding.
        let AdvanceOutcome::Advanced {
            generation: rollback_generation,
            deployment_id: rollback_id,
        } = advance_desired(&pool, &target.id, "rollback-sha", TargetIntent::Rollback)
            .await
            .expect("advance rollback")
        else {
            panic!("rollback advance must allocate");
        };
        drive_to_activating(&pool, &target.id, &rollback_id, rollback_generation).await;
        sqlx::query("UPDATE target_deployment SET status = 'cancelled' WHERE id = ?")
            .bind(&rollback_id)
            .execute(&pool)
            .await
            .expect("cancel rollback attempt");
        let cancelled = try_activate(
            &pool,
            &target.id,
            &rollback_id,
            rollback_generation,
            Some(&other),
        )
        .await
        .expect("cancelled rollback activation");
        assert!(matches!(
            cancelled,
            ActivationOutcome::RefusedState {
                current: TargetDeployStatus::Cancelled
            }
        ));

        // A rollback attempt that a newer generation superseded is stale:
        // even an activating rollback cannot flip the serving binding.
        let AdvanceOutcome::Advanced {
            generation: rollback2_generation,
            deployment_id: rollback2_id,
        } = advance_desired(&pool, &target.id, "rollback-2", TargetIntent::Rollback)
            .await
            .expect("advance rollback 2")
        else {
            panic!("second rollback advance must allocate");
        };
        drive_to_activating(&pool, &target.id, &rollback2_id, rollback2_generation).await;
        let AdvanceOutcome::Advanced { .. } =
            advance_desired(&pool, &target.id, "newer", TargetIntent::Deploy)
                .await
                .expect("newer deploy")
        else {
            panic!("newer deploy must allocate");
        };
        let stale_rollback = try_activate(
            &pool,
            &target.id,
            &rollback2_id,
            rollback2_generation,
            Some(&other),
        )
        .await
        .expect("stale rollback activation");
        assert!(matches!(
            stale_rollback,
            ActivationOutcome::RefusedStale { .. }
        ));

        let target_now = get_target(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(target_now.serving_sha.as_deref(), Some("aaa"));
        assert_eq!(
            target_now.serving_deployment_id.as_deref(),
            Some(deployment_id.as_str())
        );
        let serving_still = get_deployment(&pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(
            serving_still.activated_config_fingerprint.as_deref(),
            Some(fingerprint.as_str())
        );
    }

    /// The driver picks up only the current generation's oldest queued
    /// attempt: superseded rows are never driven, so a stale row can
    /// neither activate nor publish.
    #[tokio::test]
    async fn next_queued_skips_superseded_rows() {
        let pool = memory_pool().await;
        seed_app(&pool, "driver").await;
        let target = ensure_production_target(&pool, "driver")
            .await
            .expect("prod");
        assert!(next_queued(&pool, &target.id)
            .await
            .expect("read")
            .is_none());
        let AdvanceOutcome::Advanced {
            deployment_id: old_id,
            ..
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        let AdvanceOutcome::Advanced {
            deployment_id: new_id,
            ..
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Deploy)
            .await
            .expect("advance bbb")
        else {
            panic!("newer SHA must allocate");
        };
        let next = next_queued(&pool, &target.id)
            .await
            .expect("read")
            .expect("current queued row");
        assert_eq!(next.id, new_id);
        assert_eq!(next.sha, "bbb");
        // Driving it past queued removes it from the driver's view.
        let outcome = transition(
            &pool,
            &target.id,
            &new_id,
            next.generation,
            TargetDeployStatus::Building,
            None,
        )
        .await
        .expect("step");
        assert_eq!(outcome, TransitionOutcome::Applied);
        assert!(next_queued(&pool, &target.id)
            .await
            .expect("read")
            .is_none());
        // The superseded row stays closed, whatever the driver does.
        let old = get_deployment(&pool, &old_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(old.status, TargetDeployStatus::Superseded);
    }

    /// A failed migration closes the attempt row while the serving pointer
    /// stays exactly where it was: old route on a redeploy, NULL (unrouted,
    /// never live) on a first deploy.
    #[tokio::test]
    async fn failed_migration_leaves_serving_state_unresolved() {
        let pool = memory_pool().await;
        seed_app(&pool, "migfail").await;
        let target = ensure_production_target(&pool, "migfail")
            .await
            .expect("prod");
        // First deploy fails in Migrating: the target stays unrouted.
        let AdvanceOutcome::Advanced {
            generation: first_generation,
            deployment_id: first_id,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
        ] {
            assert_eq!(
                transition(&pool, &target.id, &first_id, first_generation, next, None)
                    .await
                    .expect("step"),
                TransitionOutcome::Applied
            );
        }
        assert_eq!(
            transition(
                &pool,
                &target.id,
                &first_id,
                first_generation,
                TargetDeployStatus::Failed,
                Some("migration boom")
            )
            .await
            .expect("fail"),
            TransitionOutcome::Applied
        );
        let unrouted = get_target(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(
            unrouted.serving_sha, None,
            "a failed first deploy is never live"
        );
        assert_eq!(unrouted.desired_sha.as_deref(), Some("aaa"));
        // A later SHA serves; the next attempt's failed migration keeps the
        // old route instead of clearing it.
        let AdvanceOutcome::Advanced {
            generation: second_generation,
            deployment_id: second_id,
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Deploy)
            .await
            .expect("advance bbb")
        else {
            panic!("newer SHA must allocate");
        };
        drive_to_activating(&pool, &target.id, &second_id, second_generation).await;
        assert!(
            try_activate(&pool, &target.id, &second_id, second_generation, None)
                .await
                .expect("activate bbb")
                .is_applied()
        );
        let AdvanceOutcome::Advanced {
            generation: third_generation,
            deployment_id: third_id,
        } = advance_desired(&pool, &target.id, "ccc", TargetIntent::Deploy)
            .await
            .expect("advance ccc")
        else {
            panic!("newer SHA must allocate");
        };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
        ] {
            assert_eq!(
                transition(&pool, &target.id, &third_id, third_generation, next, None)
                    .await
                    .expect("step"),
                TransitionOutcome::Applied
            );
        }
        assert_eq!(
            transition(
                &pool,
                &target.id,
                &third_id,
                third_generation,
                TargetDeployStatus::Failed,
                Some("migration boom")
            )
            .await
            .expect("fail ccc"),
            TransitionOutcome::Applied
        );
        let kept = get_target(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(
            kept.serving_sha.as_deref(),
            Some("bbb"),
            "a failed migration never moves the serving pointer"
        );
    }

    /// The pinned tip stays refused across repeated observations; only an
    /// explicit resume or a genuinely new SHA advances the target again.
    #[tokio::test]
    async fn pinned_tip_blocks_same_sha_until_resume_or_new_sha() {
        let pool = memory_pool().await;
        seed_app(&pool, "pin").await;
        let target = ensure_production_target(&pool, "pin").await.expect("prod");
        let AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        drive_to_activating(&pool, &target.id, &deployment_id, generation).await;
        assert!(
            try_activate(&pool, &target.id, &deployment_id, generation, None)
                .await
                .expect("activate")
                .is_applied()
        );
        let pin = record_pin(&pool, &target.id, PinReason::Stop, "aaa")
            .await
            .expect("pin");
        assert!(pin.stopped_serving, "pinning closes the live serving row");
        // The reconciler re-observes the same tip: refused, no new row.
        assert_eq!(
            advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
                .await
                .expect("repeat tip"),
            AdvanceOutcome::RefusedPinned {
                pinned_sha: Some("aaa".to_string())
            }
        );
        // A genuinely new SHA supersedes the pin and advances.
        let AdvanceOutcome::Advanced {
            generation: bbb_generation,
            deployment_id: bbb_id,
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Deploy)
            .await
            .expect("new sha")
        else {
            panic!("new upstream SHA advances past the pin");
        };
        let unpinned = get_target(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(unpinned.pinned_sha, None);
        // Same story the other way: pin again, resume explicitly, then the
        // still-queued attempt for that SHA proceeds instead of duplicating.
        record_pin(&pool, &target.id, PinReason::Rollback, "bbb")
            .await
            .expect("re-pin");
        assert_eq!(
            advance_desired(&pool, &target.id, "bbb", TargetIntent::Deploy)
                .await
                .expect("repeat pinned"),
            AdvanceOutcome::RefusedPinned {
                pinned_sha: Some("bbb".to_string())
            }
        );
        assert!(resume_target(&pool, &target.id).await.expect("resume"));
        assert!(
            !resume_target(&pool, &target.id)
                .await
                .expect("resume again"),
            "resume with no pin is a no-op"
        );
        assert_eq!(
            advance_desired(&pool, &target.id, "bbb", TargetIntent::Resume)
                .await
                .expect("after resume"),
            AdvanceOutcome::CoalescedSameSha {
                generation: bbb_generation
            },
            "resume unblocks the queued attempt instead of forking a second one"
        );
        drive_to_activating(&pool, &target.id, &bbb_id, bbb_generation).await;
        assert!(
            try_activate(&pool, &target.id, &bbb_id, bbb_generation, None)
                .await
                .expect("activate bbb")
                .is_applied()
        );
    }

    /// A rollback advances to an older SHA while the rejected tip is still
    /// upstream: the pin must survive the rollback's own advance, or the
    /// next reconcile pass would redeploy the rejected tip.
    #[tokio::test]
    async fn rollback_advance_keeps_the_pin() {
        let pool = memory_pool().await;
        seed_app(&pool, "rbpin").await;
        let target = ensure_production_target(&pool, "rbpin")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced { generation: g1, .. } =
            advance_desired(&pool, &target.id, "bad", TargetIntent::Deploy)
                .await
                .expect("deploy bad")
        else {
            panic!("first advance must allocate");
        };
        record_pin(&pool, &target.id, PinReason::Rollback, "bad")
            .await
            .expect("pin bad");
        // The rollback's own advance to the older SHA keeps the pin.
        let AdvanceOutcome::Advanced {
            generation: g2,
            deployment_id: rb_id,
        } = advance_desired(&pool, &target.id, "good", TargetIntent::Rollback)
            .await
            .expect("rollback advance")
        else {
            panic!("rollback advance must allocate");
        };
        assert!(g2 > g1, "rollback moves the generation forward");
        let target = get_target(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(target.pinned_sha.as_deref(), Some("bad"));
        // The rejected tip stays refused.
        assert!(matches!(
            advance_desired(&pool, &target.id, "bad", TargetIntent::Deploy)
                .await
                .expect("repeat bad"),
            AdvanceOutcome::RefusedPinned { .. }
        ));
        // The coalesce helper finds the rollback's live row for its owner
        // while nothing newer superseded it.
        let open = open_deployment(&pool, &target.id, g2)
            .await
            .expect("open")
            .expect("row");
        assert_eq!(open.id, rb_id);
        // A genuinely new SHA clears the pin and supersedes the rollback's
        // queued row, like every older queued attempt.
        assert!(matches!(
            advance_desired(&pool, &target.id, "new", TargetIntent::Deploy)
                .await
                .expect("new sha"),
            AdvanceOutcome::Advanced { .. }
        ));
        let target = get_target(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(target.pinned_sha, None);
        assert!(open_deployment(&pool, &target.id, g2)
            .await
            .expect("superseded")
            .is_none());
        assert!(open_deployment(&pool, &target.id, g2 + 99)
            .await
            .expect("missing")
            .is_none());
    }

    /// `fail_if_queued` is the single-edge subset `Queued → Failed`: it
    /// closes a still-queued row at this generation, and ignores a stale
    /// generation or a row a concurrent fence adoption already moved to
    /// `Building` — that run owns the attempt and reports its own
    /// outcome.
    #[tokio::test]
    async fn fail_if_queued_only_closes_still_queued_rows() {
        let pool = memory_pool().await;
        seed_app(&pool, "fq").await;
        let target = ensure_production_target(&pool, "fq").await.expect("prod");
        let AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Rollback)
            .await
            .expect("advance")
        else {
            panic!("must allocate");
        };
        assert_eq!(
            fail_if_queued(&pool, &target.id, &deployment_id, generation, "gone")
                .await
                .expect("close"),
            FailQueuedOutcome::Applied
        );
        let row = get_deployment(&pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.status, TargetDeployStatus::Failed);
        assert_eq!(row.error.as_deref(), Some("gone"));
        // A second close is not a second transition: the row already left
        // `queued`, so it is ignored instead of rewritten.
        assert_eq!(
            fail_if_queued(&pool, &target.id, &deployment_id, generation, "again")
                .await
                .expect("reclose"),
            FailQueuedOutcome::Ignored
        );
        // A row a concurrent fence adoption moved to `Building` is owned
        // by that run: the close is ignored and the row is untouched.
        let AdvanceOutcome::Advanced {
            generation: g2,
            deployment_id: live_id,
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Rollback)
            .await
            .expect("advance live")
        else {
            panic!("must allocate");
        };
        assert_eq!(
            transition(
                &pool,
                &target.id,
                &live_id,
                g2,
                TargetDeployStatus::Building,
                None
            )
            .await
            .expect("adopt"),
            TransitionOutcome::Applied
        );
        assert_eq!(
            fail_if_queued(&pool, &target.id, &live_id, g2, "late")
                .await
                .expect("close adopted"),
            FailQueuedOutcome::Ignored
        );
        let live = get_deployment(&pool, &live_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(live.status, TargetDeployStatus::Building);
        assert_eq!(live.error, None);
        // A stale generation never writes, even when the row is queued:
        // the newer advance below superseded nothing here (the live row
        // is `Building`, not `queued`), so the close must refuse on the
        // generation fence alone.
        let AdvanceOutcome::Advanced { .. } =
            advance_desired(&pool, &target.id, "ccc", TargetIntent::Deploy)
                .await
                .expect("advance newer")
        else {
            panic!("must allocate");
        };
        assert_eq!(
            fail_if_queued(&pool, &target.id, &live_id, g2, "stale")
                .await
                .expect("close stale"),
            FailQueuedOutcome::Ignored
        );
        let live = get_deployment(&pool, &live_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(live.status, TargetDeployStatus::Building);
    }

    /// Queued rows coalesce forward: only the newest SHA keeps a live queue
    /// entry; in-flight rows are fenced by generation instead of rewritten.
    #[tokio::test]
    async fn newer_queued_coalesces_older_queued() {
        let pool = memory_pool().await;
        seed_app(&pool, "coalesce").await;
        let target = ensure_production_target(&pool, "coalesce")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced {
            deployment_id: first_id,
            ..
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        // Same SHA re-observed while queued: no new generation, no new row.
        assert!(matches!(
            advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
                .await
                .expect("repeat"),
            AdvanceOutcome::CoalescedSameSha { .. }
        ));
        let AdvanceOutcome::Advanced {
            generation: second_generation,
            deployment_id: second_id,
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Deploy)
            .await
            .expect("advance bbb")
        else {
            panic!("newer SHA must allocate");
        };
        let first = get_deployment(&pool, &first_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(first.status, TargetDeployStatus::Superseded);
        let second = get_deployment(&pool, &second_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(second.status, TargetDeployStatus::Queued);
        assert_eq!(second.generation, second_generation);
    }

    /// Parallel advances serialize under `BEGIN IMMEDIATE`: every distinct
    /// SHA allocates exactly one generation, with no gaps, dupes, or
    /// `database is locked` errors. (DEFERRED transactions let concurrent
    /// read-then-write transactions collide on the lock upgrade under WAL.)
    #[tokio::test]
    async fn concurrent_advances_serialize_without_busy_errors() {
        let pool = memory_pool().await;
        seed_app(&pool, "parallel").await;
        let target = ensure_production_target(&pool, "parallel")
            .await
            .expect("prod");
        let base = target.current_generation;
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(4));
        let mut set = tokio::task::JoinSet::new();
        for i in 0..4 {
            let pool = pool.clone();
            let target_id = target.id.clone();
            let barrier = barrier.clone();
            set.spawn(async move {
                barrier.wait().await;
                advance_desired(
                    &pool,
                    &target_id,
                    &format!("sha{}", i),
                    TargetIntent::Deploy,
                )
                .await
            });
        }
        let mut generations = Vec::new();
        while let Some(outcome) = set.join_next().await {
            match outcome.expect("task").expect("advance") {
                AdvanceOutcome::Advanced { generation, .. } => generations.push(generation),
                other => panic!("distinct SHAs must all advance, got {other:?}"),
            }
        }
        generations.sort_unstable();
        assert_eq!(
            generations,
            vec![base + 1, base + 2, base + 3, base + 4],
            "concurrent advances allocate contiguous generations"
        );
    }

    /// An advance racing a pin stays consistent either way: both writers
    /// serialize (no lock errors), the generation bumps exactly once, and
    /// the final row is one of the two legal orders — never a torn mix.
    #[tokio::test]
    async fn concurrent_advance_and_pin_stay_consistent() {
        let pool = memory_pool().await;
        seed_app(&pool, "race-pin").await;
        let target = ensure_production_target(&pool, "race-pin")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        drive_to_activating(&pool, &target.id, &deployment_id, generation).await;
        assert!(
            try_activate(&pool, &target.id, &deployment_id, generation, None)
                .await
                .expect("activate")
                .is_applied()
        );
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let adv_pool = pool.clone();
        let adv_id = target.id.clone();
        let adv_barrier = barrier.clone();
        let advancing = tokio::spawn(async move {
            adv_barrier.wait().await;
            advance_desired(&adv_pool, &adv_id, "bbb", TargetIntent::Deploy).await
        });
        let pin_pool = pool.clone();
        let pin_id = target.id.clone();
        let pin_barrier = barrier.clone();
        let pinning = tokio::spawn(async move {
            pin_barrier.wait().await;
            record_pin(&pin_pool, &pin_id, PinReason::Stop, "aaa").await
        });
        let advanced = advancing.await.expect("task").expect("advance");
        assert!(advanced.is_applied(), "bbb differs from the pinned tip");
        let pin = pinning.await.expect("task").expect("pin");
        assert!(
            pin.stopped_serving,
            "the serving row was live in both orders"
        );
        let settled = get_target(&pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(settled.current_generation, generation + 1);
        assert_eq!(settled.desired_sha.as_deref(), Some("bbb"));
        assert_eq!(settled.serving_sha.as_deref(), Some("aaa"));
        assert!(
            matches!(settled.pinned_sha.as_deref(), None | Some("aaa")),
            "the pin either landed after the advance or was superseded by it"
        );
        let serving = get_deployment(&pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(serving.status, TargetDeployStatus::Stopped);
    }

    /// Cancelling out of `Activating` is refused: the route flip may already
    /// be committed, so the race resolves through activation, not cancel.
    /// Terminal rows never move again.
    #[tokio::test]
    async fn activation_race_and_terminal_rows_hold() {
        let pool = memory_pool().await;
        seed_app(&pool, "race").await;
        let target = ensure_production_target(&pool, "race").await.expect("prod");
        let AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance")
        else {
            panic!("first advance must allocate");
        };
        drive_to_activating(&pool, &target.id, &deployment_id, generation).await;
        assert_eq!(
            transition(
                &pool,
                &target.id,
                &deployment_id,
                generation,
                TargetDeployStatus::Cancelled,
                Some("operator cancel")
            )
            .await
            .expect("cancel activating"),
            TransitionOutcome::RefusedState {
                current: TargetDeployStatus::Activating
            }
        );
        assert!(
            try_activate(&pool, &target.id, &deployment_id, generation, None)
                .await
                .expect("activate")
                .is_applied()
        );
        // A terminal row refuses every later write, including its own story.
        assert_eq!(
            transition(
                &pool,
                &target.id,
                &deployment_id,
                generation,
                TargetDeployStatus::Failed,
                Some("late error")
            )
            .await
            .expect("late failed write"),
            TransitionOutcome::RefusedState {
                current: TargetDeployStatus::Serving
            }
        );
        let row = get_deployment(&pool, &deployment_id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(row.status, TargetDeployStatus::Serving);
    }

    /// The driver's queue view is oldest-first across targets at the current
    /// generation only: superseded rows never surface, and a claimed
    /// (`Building`) row leaves the view so a second tick cannot double-drive.
    #[tokio::test]
    async fn queued_attempts_skips_superseded_and_claimed() {
        let pool = memory_pool().await;
        seed_app(&pool, "queue").await;
        let first = ensure_production_target(&pool, "queue")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced {
            deployment_id: old_id,
            ..
        } = advance_desired(&pool, &first.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        assert_eq!(
            queued_attempts(&pool, 10)
                .await
                .expect("read")
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            [old_id.as_str()]
        );
        // A newer SHA supersedes the old row: the driver sees only the new one.
        let AdvanceOutcome::Advanced {
            deployment_id: new_id,
            generation: new_generation,
        } = advance_desired(&pool, &first.id, "bbb", TargetIntent::Deploy)
            .await
            .expect("advance bbb")
        else {
            panic!("newer SHA must allocate");
        };
        let visible = queued_attempts(&pool, 10).await.expect("read");
        assert_eq!(
            visible
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            [new_id.as_str()],
            "the superseded row never drives"
        );
        // Claiming it (queued -> building) removes it from the driver's view.
        assert_eq!(
            transition(
                &pool,
                &first.id,
                &new_id,
                new_generation,
                TargetDeployStatus::Building,
                None,
            )
            .await
            .expect("claim"),
            TransitionOutcome::Applied
        );
        assert!(queued_attempts(&pool, 10).await.expect("read").is_empty());
    }

    /// The driver's lost-claim cleanup supersedes only in-flight rows: a
    /// terminal row keeps its story.
    #[tokio::test]
    async fn supersede_claim_closes_in_flight_only() {
        let pool = memory_pool().await;
        seed_app(&pool, "cleanup").await;
        let target = ensure_production_target(&pool, "cleanup")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced {
            deployment_id: in_flight,
            ..
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance")
        else {
            panic!("must allocate");
        };
        assert!(supersede_claim(&pool, &target.id, &in_flight)
            .await
            .expect("close"));
        assert_eq!(
            get_deployment(&pool, &in_flight)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Superseded
        );
        // A second call (or a terminal row) changes nothing.
        assert!(!supersede_claim(&pool, &target.id, &in_flight)
            .await
            .expect("again"));
        assert!(!supersede_claim(&pool, &target.id, "no-such-row")
            .await
            .expect("missing"));
    }
    /// The deploy-conflict read: the newest in-flight row wins, a closed
    /// target reads empty, and a superseded-but-driving row still counts.
    #[tokio::test]
    async fn in_flight_deployment_names_the_driving_attempt() {
        let pool = memory_pool().await;
        seed_app(&pool, "conflict").await;
        let target = ensure_production_target(&pool, "conflict")
            .await
            .expect("prod");
        assert!(in_flight_deployment(&pool, &target.id)
            .await
            .expect("read")
            .is_none());
        let AdvanceOutcome::Advanced {
            deployment_id: first,
            generation: first_gen,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Upload)
            .await
            .expect("advance")
        else {
            panic!("must allocate");
        };
        assert_eq!(
            in_flight_deployment(&pool, &target.id)
                .await
                .expect("read")
                .expect("driving")
                .id,
            first
        );
        // The driver claims the first row before the second deploy lands:
        // the advance cannot supersede a driving row, so both stay
        // in-flight and the conflict names the newest.
        assert_eq!(
            transition(
                &pool,
                &target.id,
                &first,
                first_gen,
                TargetDeployStatus::Building,
                None,
            )
            .await
            .expect("claim"),
            TransitionOutcome::Applied
        );
        let AdvanceOutcome::Advanced {
            deployment_id: second,
            ..
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Upload)
            .await
            .expect("advance again")
        else {
            panic!("must allocate again");
        };
        assert_eq!(
            in_flight_deployment(&pool, &target.id)
                .await
                .expect("read")
                .expect("winner")
                .id,
            second
        );
        // The winner closes terminally: the older driving row still counts.
        assert_eq!(
            transition(
                &pool,
                &target.id,
                &second,
                first_gen + 1,
                TargetDeployStatus::Failed,
                Some("boom"),
            )
            .await
            .expect("fail"),
            TransitionOutcome::Applied
        );
        assert_eq!(
            in_flight_deployment(&pool, &target.id)
                .await
                .expect("read")
                .expect("older still drives")
                .id,
            first
        );
        // The older row lost its generation: only the claim cleanup can
        // close it. Afterwards the target reads empty again.
        assert!(supersede_claim(&pool, &target.id, &first)
            .await
            .expect("supersede"));
        assert!(in_flight_deployment(&pool, &target.id)
            .await
            .expect("read")
            .is_none());
    }

    async fn file_pool(name: &str) -> (SqlitePool, crate::testutil::TempDir) {
        let guard = crate::testutil::TempDir::new(name);
        let url = format!("sqlite:{}/noite.sqlite?mode=rwc", guard.path().display());
        let pool = crate::db::connect(&url).await.expect("connect");
        apply_schema(&pool).await.expect("targets schema");
        (pool, guard)
    }

    /// `orphan_eligible` is the age table the 409 gate and the sweep share:
    /// closed rows never eligible, fresh rows never eligible, queued rows
    /// need their own (longer) budget and are spared entirely when the
    /// caller passes `None` (the boot sweep, before the driver ticks).
    #[tokio::test]
    async fn orphan_eligible_encodes_the_age_table() {
        let now_ms = chrono::DateTime::parse_from_rfc3339("2026-06-01T00:00:00.000Z")
            .expect("now")
            .timestamp_millis();
        let at = |ago_ms: i64| {
            chrono::DateTime::from_timestamp_millis(now_ms - ago_ms)
                .expect("at")
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let row = |status: TargetDeployStatus, updated_at: String| TargetDeployment {
            id: "d".to_string(),
            target_id: "t".to_string(),
            generation: 1,
            sha: "aaa".to_string(),
            intent: TargetIntent::Deploy,
            status,
            error: None,
            deploy_id: None,
            activated_config_fingerprint: None,
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            updated_at,
        };
        // Closed rows are history, however old.
        for status in [
            TargetDeployStatus::Serving,
            TargetDeployStatus::Superseded,
            TargetDeployStatus::Failed,
            TargetDeployStatus::Cancelled,
            TargetDeployStatus::Stopped,
        ] {
            assert!(
                !orphan_eligible(&row(status, at(10_000_000)), now_ms, 60_000, None),
                "{status:?} must never be eligible"
            );
        }
        // Fresh in-flight rows are driving, not orphaned.
        for status in [
            TargetDeployStatus::Queued,
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
        ] {
            assert!(
                !orphan_eligible(&row(status, at(1_000)), now_ms, 60_000, Some(120_000)),
                "{status:?} fresh must not be eligible"
            );
        }
        // Non-queued stages share the stall budget.
        for status in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
        ] {
            assert!(
                orphan_eligible(&row(status, at(61_000)), now_ms, 60_000, None),
                "{status:?} stale must be eligible even when queued rows are spared"
            );
        }
        // Queued rows need their own longer budget, and `None` spares them.
        assert!(
            !orphan_eligible(
                &row(TargetDeployStatus::Queued, at(61_000)),
                now_ms,
                60_000,
                Some(120_000)
            ),
            "queued within its own budget must not be eligible"
        );
        assert!(
            orphan_eligible(
                &row(TargetDeployStatus::Queued, at(121_000)),
                now_ms,
                60_000,
                Some(120_000)
            ),
            "queued past its own budget must be eligible"
        );
        assert!(
            !orphan_eligible(
                &row(TargetDeployStatus::Queued, at(10_000_000)),
                now_ms,
                60_000,
                None
            ),
            "boot must spare queued rows the driver is about to claim"
        );
        // An unparsable timestamp fails closed toward keeping the row.
        assert!(!orphan_eligible(
            &row(TargetDeployStatus::Checking, "not a timestamp".to_string()),
            now_ms,
            60_000,
            None
        ));
    }

    /// Restart scenario: a crash leaves in-flight rows with no live token;
    /// the boot sweep closes the stranded non-queued row but spares the
    /// queued one the driver is about to claim, the periodic sweep closes
    /// that too once it outlives its own budget — and the next upload
    /// advances instead of 409ing on the dead attempt forever.
    #[tokio::test]
    async fn sweep_closes_restart_orphans_and_unblocks_upload() {
        let (pool, _guard) = file_pool("noite-target-sweep").await;
        seed_app(&pool, "orphan").await;
        let target = ensure_production_target(&pool, "orphan")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced {
            deployment_id: stuck_id,
            generation: stuck_gen,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Upload)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        for next in [TargetDeployStatus::Building, TargetDeployStatus::Checking] {
            assert_eq!(
                transition(&pool, &target.id, &stuck_id, stuck_gen, next, None)
                    .await
                    .expect("step"),
                TransitionOutcome::Applied
            );
        }
        // The crash: the row stops moving with no live run behind it.
        sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&stuck_id)
            .execute(&pool)
            .await
            .expect("backdate");
        // Boot: closes the stranded row, spares nothing else.
        let closed = sweep_orphaned_attempts(&pool, 60_000, None, &|_: &str| false)
            .await
            .expect("boot sweep");
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].deployment_id, stuck_id);
        assert_eq!(
            get_deployment(&pool, &stuck_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Failed
        );
        // The queued successor is spared by the boot sweep (the driver is
        // about to claim it), then closed by the periodic sweep once stale.
        let AdvanceOutcome::Advanced {
            deployment_id: queued_id,
            ..
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Upload)
            .await
            .expect("advance bbb")
        else {
            panic!("successor must allocate");
        };
        let spared = sweep_orphaned_attempts(&pool, 60_000, None, &|_: &str| false)
            .await
            .expect("boot sweep spares queued");
        assert!(spared.is_empty());
        assert_eq!(
            get_deployment(&pool, &queued_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Queued
        );
        sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&queued_id)
            .execute(&pool)
            .await
            .expect("backdate");
        // A live token still protects the row; without one it closes.
        let held =
            sweep_orphaned_attempts(&pool, 60_000, Some(120_000), &|id: &str| id == queued_id)
                .await
                .expect("sweep with live token");
        assert!(held.is_empty());
        let closed = sweep_orphaned_attempts(&pool, 60_000, Some(120_000), &|_: &str| false)
            .await
            .expect("periodic sweep");
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].deployment_id, queued_id);
        // Nothing in flight: the next upload advances instead of 409ing.
        assert!(in_flight_deployment(&pool, &target.id)
            .await
            .expect("read")
            .is_none());
        let orphan = OrphanRule {
            older_than_ms: 60_000,
            queued_older_than_ms: Some(120_000),
            has_token: &|_: &str| false,
        };
        assert!(advance_desired_unless_in_flight(
            &pool,
            &target.id,
            "ccc",
            TargetIntent::Upload,
            &orphan
        )
        .await
        .expect("strict advance")
        .is_applied());
    }

    /// Should-fix 2: the strict advance shares the 409 pre-check's orphan
    /// rule inside its own transaction. A stale, tokenless row closes there
    /// and the upload proceeds (no 409 naming a dead attempt the sweep has
    /// not reached yet); a row with a live token still refuses.
    #[tokio::test]
    async fn strict_advance_closes_tokenless_orphans_but_refuses_live_rows() {
        let (pool, _guard) = file_pool("noite-target-strict-orphan").await;
        seed_app(&pool, "strict").await;
        let target = ensure_production_target(&pool, "strict")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced {
            deployment_id: dead_id,
            generation: dead_gen,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Upload)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        assert_eq!(
            transition(
                &pool,
                &target.id,
                &dead_id,
                dead_gen,
                TargetDeployStatus::Building,
                None
            )
            .await
            .expect("step"),
            TransitionOutcome::Applied
        );
        // The run died mid-build with no token behind its row.
        sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&dead_id)
            .execute(&pool)
            .await
            .expect("backdate");
        let orphan = OrphanRule {
            older_than_ms: 60_000,
            queued_older_than_ms: Some(120_000),
            has_token: &|_: &str| false,
        };
        assert!(advance_desired_unless_in_flight(
            &pool,
            &target.id,
            "bbb",
            TargetIntent::Upload,
            &orphan
        )
        .await
        .expect("strict advance over the orphan")
        .is_applied());
        assert_eq!(
            get_deployment(&pool, &dead_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Failed
        );
        // A row with a live token behind it still refuses, naming the winner.
        let AdvanceOutcome::Advanced {
            deployment_id: live_id,
            ..
        } = advance_desired(&pool, &target.id, "ccc", TargetIntent::Upload)
            .await
            .expect("advance ccc")
        else {
            panic!("successor must allocate");
        };
        let live = OrphanRule {
            older_than_ms: 60_000,
            queued_older_than_ms: Some(120_000),
            has_token: &|id: &str| id == live_id,
        };
        assert!(matches!(
            advance_desired_unless_in_flight(&pool, &target.id, "ddd", TargetIntent::Upload, &live)
                .await
                .expect("strict advance over the live row"),
            AdvanceOutcome::RefusedInFlight { deployment_id } if deployment_id == live_id
        ));
    }
    /// The strict advance closes *every* sweepable in-flight row in its
    /// transaction, not just the newest: a dead attempt holding several
    /// databases (plus an older orphan behind a newer one) clears in one
    /// upload, while a still-owned row refuses and names the live one.
    #[tokio::test]
    async fn strict_advance_closes_every_sweepable_orphan() {
        let pool = memory_pool().await;
        seed_app(&pool, "multi").await;
        let target = ensure_production_target(&pool, "multi")
            .await
            .expect("prod");
        let mut orphans = Vec::new();
        for sha in ["aaa", "bbb"] {
            let AdvanceOutcome::Advanced {
                deployment_id,
                generation,
            } = advance_desired(&pool, &target.id, sha, TargetIntent::Upload)
                .await
                .expect("advance")
            else {
                panic!("advance must allocate");
            };
            drive_to_activating(&pool, &target.id, &deployment_id, generation).await;
            sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = ?")
                .bind("2020-01-01T00:00:00.000Z")
                .bind(&deployment_id)
                .execute(&pool)
                .await
                .expect("backdate");
            orphans.push(deployment_id);
        }
        let AdvanceOutcome::Advanced {
            deployment_id: live_id,
            ..
        } = advance_desired(&pool, &target.id, "ccc", TargetIntent::Upload)
            .await
            .expect("advance ccc")
        else {
            panic!("successor must allocate");
        };
        // The live row is fresh (a token behind it anyway): it refuses and
        // names itself, while both older orphans close in the same
        // transaction.
        let live = OrphanRule {
            older_than_ms: 60_000,
            queued_older_than_ms: Some(120_000),
            has_token: &|id: &str| id == live_id,
        };
        assert!(matches!(
            advance_desired_unless_in_flight(&pool, &target.id, "ddd", TargetIntent::Upload, &live)
                .await
                .expect("strict advance"),
            AdvanceOutcome::RefusedInFlight { deployment_id } if deployment_id == live_id
        ));
        for orphan in &orphans {
            assert_eq!(
                get_deployment(&pool, orphan)
                    .await
                    .expect("read")
                    .expect("row")
                    .status,
                TargetDeployStatus::Failed,
                "{orphan} closes in-transaction"
            );
        }
        assert!(
            get_deployment(&pool, &live_id)
                .await
                .expect("read")
                .expect("row")
                .status
                .is_in_flight(),
            "the live row stays in flight"
        );
        // Once its token is gone and it ages out, one strict advance closes
        // everything left and proceeds.
        sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&live_id)
            .execute(&pool)
            .await
            .expect("backdate live");
        let orphan = OrphanRule {
            older_than_ms: 60_000,
            queued_older_than_ms: Some(120_000),
            has_token: &|_: &str| false,
        };
        assert!(advance_desired_unless_in_flight(
            &pool,
            &target.id,
            "eee",
            TargetIntent::Upload,
            &orphan
        )
        .await
        .expect("strict advance over orphans")
        .is_applied());
    }
    /// The queued budget never closes a row before the missing-bundle grace:
    /// a queued attempt waits for the app claim behind a running deploy, and
    /// the bundle it needs may itself arrive late.
    #[test]
    fn queued_budget_covers_the_bundle_grace() {
        assert_eq!(queued_orphan_budget_ms(360_000, 900), 900_000);
        assert_eq!(queued_orphan_budget_ms(360_000, 60), 720_000);
        assert_eq!(queued_orphan_budget_ms(1_000_000, 60), 2_000_000);
    }

    /// N1: a long-running deploy (git push, rollback, environment — every
    /// Auto-entered run aliases its token under its attempt id, so the sweep
    /// sees a live owner) survives the periodic sweep past the stall budget,
    /// while a genuinely orphaned row with no token is still swept.
    #[tokio::test]
    async fn a_live_attempt_survives_the_sweep_while_an_orphan_closes() {
        let (pool, _guard) = file_pool("noite-target-live").await;
        seed_app(&pool, "live").await;
        let target = ensure_production_target(&pool, "live").await.expect("prod");
        let AdvanceOutcome::Advanced {
            deployment_id: live_id,
            generation: live_gen,
        } = advance_desired(&pool, &target.id, "aaa", TargetIntent::Deploy)
            .await
            .expect("advance aaa")
        else {
            panic!("first advance must allocate");
        };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
        ] {
            assert_eq!(
                transition(&pool, &target.id, &live_id, live_gen, next, None)
                    .await
                    .expect("step"),
                TransitionOutcome::Applied
            );
        }
        // The deploy sits in its staged migrate, far past the sweep budget —
        // exactly where a git-push deploy spends its build and migrations.
        sqlx::query("UPDATE target_deployment SET updated_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(&live_id)
            .execute(&pool)
            .await
            .expect("backdate");
        let spared =
            sweep_orphaned_attempts(&pool, 60_000, Some(120_000), &|id: &str| id == live_id)
                .await
                .expect("sweep spares the live run");
        assert!(spared.is_empty());
        assert_eq!(
            get_deployment(&pool, &live_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Migrating
        );
        // The run ends with no token behind the row: the next tick sweeps it.
        let closed = sweep_orphaned_attempts(&pool, 60_000, Some(120_000), &|_: &str| false)
            .await
            .expect("sweep closes the orphan");
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].deployment_id, live_id);
    }

    /// `force_cancel_attempt` moves a still in-flight row to cancelled (a
    /// repeat re-closes idempotently; the stop already took effect), while
    /// a pipeline-closed row or a miss refuses — so the cancel handler
    /// answers 200 exactly when the stop owns the row.
    #[tokio::test]
    async fn force_cancel_closes_only_in_flight_rows() {
        let pool = memory_pool().await;
        seed_app(&pool, "forcecancel").await;
        let target = ensure_production_target(&pool, "forcecancel")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(&pool, &target.id, "aaa", TargetIntent::Upload)
                .await
                .expect("advance aaa")
        else {
            panic!("advance must allocate");
        };
        assert!(force_cancel_attempt(&pool, &deployment_id, "stop")
            .await
            .expect("force"));
        assert_eq!(
            get_deployment(&pool, &deployment_id)
                .await
                .expect("read")
                .expect("row")
                .status,
            TargetDeployStatus::Cancelled
        );
        // Re-closing an already-cancelled row is idempotent (the stop
        // already took effect); pipeline-closed rows and misses refuse.
        assert!(force_cancel_attempt(&pool, &deployment_id, "stop")
            .await
            .expect("repeat"));
        let AdvanceOutcome::Advanced {
            deployment_id: failed_id,
            generation: failed_gen,
        } = advance_desired(&pool, &target.id, "bbb", TargetIntent::Upload)
            .await
            .expect("advance bbb")
        else {
            panic!("successor must allocate");
        };
        assert_eq!(
            transition(
                &pool,
                &target.id,
                &failed_id,
                failed_gen,
                TargetDeployStatus::Failed,
                Some("boom")
            )
            .await
            .expect("fail"),
            TransitionOutcome::Applied
        );
        assert!(!force_cancel_attempt(&pool, &failed_id, "stop")
            .await
            .expect("closed"));
        assert!(!force_cancel_attempt(&pool, "missing", "stop")
            .await
            .expect("missing"));
    }

    /// Concurrent strict advances fork no second attempt: one winner
    /// advances, every loser names it, and an idempotent retry of the
    /// winner's SHA coalesces instead of refusing.
    #[tokio::test]
    async fn concurrent_strict_advances_elect_one_winner() {
        let (pool, _guard) = file_pool("noite-target-race").await;
        seed_app(&pool, "race").await;
        let target = ensure_production_target(&pool, "race").await.expect("prod");
        let target_id = target.id.clone();
        let mut handles = Vec::new();
        for i in 0..8 {
            let pool = pool.clone();
            let target_id = target_id.clone();
            handles.push(tokio::spawn(async move {
                let orphan = OrphanRule {
                    older_than_ms: 60_000,
                    queued_older_than_ms: Some(120_000),
                    has_token: &|_: &str| false,
                };
                advance_desired_unless_in_flight(
                    &pool,
                    &target_id,
                    &format!("sha-{i}"),
                    TargetIntent::Upload,
                    &orphan,
                )
                .await
                .expect("strict advance")
            }));
        }
        let mut advanced = Vec::new();
        let mut refused = Vec::new();
        for handle in handles {
            match handle.await.expect("join") {
                AdvanceOutcome::Advanced { deployment_id, .. } => advanced.push(deployment_id),
                AdvanceOutcome::RefusedInFlight { deployment_id } => refused.push(deployment_id),
                other => panic!("unexpected strict outcome: {other:?}"),
            }
        }
        assert_eq!(advanced.len(), 1, "exactly one upload must win");
        assert_eq!(refused.len(), 7);
        for loser in &refused {
            assert_eq!(*loser, advanced[0], "every loser must name the winner");
        }
        let winner = in_flight_deployment(&pool, &target_id)
            .await
            .expect("read")
            .expect("driving");
        assert_eq!(winner.id, advanced[0]);
        let live = OrphanRule {
            older_than_ms: 60_000,
            queued_older_than_ms: Some(120_000),
            has_token: &|_: &str| true,
        };
        // The winner's own SHA retries coalesce; a new SHA still refuses.
        let winner_sha = winner.sha.clone();
        assert!(matches!(
            advance_desired_unless_in_flight(
                &pool,
                &target_id,
                &winner_sha,
                TargetIntent::Upload,
                &live
            )
            .await
            .expect("retry"),
            AdvanceOutcome::CoalescedSameSha { .. }
        ));
        assert!(matches!(
            advance_desired_unless_in_flight(
                &pool,
                &target_id,
                "sha-new",
                TargetIntent::Upload,
                &live
            )
            .await
            .expect("late"),
            AdvanceOutcome::RefusedInFlight { .. }
        ));
    }
    /// Should-fix 3: the persisted hold round-trips (record → list →
    /// clear), overwrites idempotently, and clearing a missing row is a
    /// no-op — every release path calls clear unconditionally.
    #[tokio::test]
    async fn divert_hold_round_trips_and_clears_idempotently() {
        let (pool, _guard) = file_pool("noite-target-hold").await;
        assert!(list_divert_holds(&pool).await.expect("list").is_empty());
        record_divert_hold(&pool, "app:a", "a", None, r#"[["w","abc"]]"#, "w")
            .await
            .expect("record");
        record_divert_hold(&pool, "env:e", "a", Some("e"), r#"[["w","def"]]"#, "w")
            .await
            .expect("record env");
        // A retried record overwrites the pins instead of duplicating.
        record_divert_hold(&pool, "app:a", "a", None, r#"[["w","xyz"]]"#, "w")
            .await
            .expect("re-record");
        let holds = list_divert_holds(&pool).await.expect("list");
        assert_eq!(holds.len(), 2);
        let app_hold = holds
            .iter()
            .find(|h| h.hold_key == "app:a")
            .expect("app hold");
        assert_eq!(app_hold.pins_json, r#"[["w","xyz"]]"#);
        assert_eq!(app_hold.primary_script, "w");
        assert_eq!(app_hold.environment_id, None);
        clear_divert_hold(&pool, "app:a").await.expect("clear");
        clear_divert_hold(&pool, "app:a")
            .await
            .expect("clear repeats");
        clear_divert_hold(&pool, "missing")
            .await
            .expect("clear missing");
        let holds = list_divert_holds(&pool).await.expect("list");
        assert_eq!(holds.len(), 1);
        assert_eq!(holds[0].hold_key, "env:e");
    }
    /// The dead-lock recovery maps a worker-side holder back to the
    /// deployment that drove it: unknown ids are never ours to release, and
    /// neither is another app's attempt (the holder id rides in a
    /// tenant-controlled error, so a forged holder naming a sibling app's
    /// attempt must stay invisible). A deployment id that resolves to
    /// nothing (a tip deploy whose row write failed carries its sha) keeps
    /// the old behaviour — the closure check stays app-scoped.
    #[tokio::test]
    async fn void_migration_attempt_maps_holder_to_deployment() {
        let (pool, _guard) = file_pool("noite-target-migatt").await;
        assert!(find_void_migration_attempt(&pool, "migatt_dead", "a")
            .await
            .expect("find")
            .is_none());
        record_void_migration_attempt(&pool, "migatt_dead", "deploy-1")
            .await
            .expect("record");
        assert_eq!(
            find_void_migration_attempt(&pool, "migatt_dead", "a")
                .await
                .expect("find")
                .expect("row"),
            VoidMigrationAttempt {
                attempt_id: "migatt_dead".to_string(),
                deployment_id: "deploy-1".to_string(),
            }
        );
        record_void_migration_attempt(&pool, "migatt_dead", "deploy-2")
            .await
            .expect("re-record");
        assert_eq!(
            find_void_migration_attempt(&pool, "migatt_dead", "a")
                .await
                .expect("find")
                .expect("row")
                .deployment_id,
            "deploy-2"
        );
    }

    /// A holder minted by a sibling app's deploy never resolves: the lookup
    /// joins the deployment id back to its owning app through the unified
    /// target rows, and a row owned elsewhere reads as unknown.
    #[tokio::test]
    async fn void_migration_attempt_is_invisible_to_other_apps() {
        let pool = memory_pool().await;
        seed_app(&pool, "owner").await;
        seed_app(&pool, "sibling").await;
        let owner_target = ensure_production_target(&pool, "owner")
            .await
            .expect("prod");
        let AdvanceOutcome::Advanced { deployment_id, .. } =
            advance_desired(&pool, &owner_target.id, "aaa", TargetIntent::Deploy)
                .await
                .expect("advance")
        else {
            panic!("first advance must allocate");
        };
        record_void_migration_attempt(&pool, "migatt_owned", &deployment_id)
            .await
            .expect("record");
        assert!(
            find_void_migration_attempt(&pool, "migatt_owned", "owner")
                .await
                .expect("find")
                .is_some(),
            "the owning app resolves its attempt"
        );
        assert!(
            find_void_migration_attempt(&pool, "migatt_owned", "sibling")
                .await
                .expect("find")
                .is_none(),
            "a sibling app must not resolve another app's attempt"
        );
    }

    /// The attempt table stays bounded: recording past the per-app budget
    /// prunes the oldest rows, newest kept.
    #[tokio::test]
    async fn void_migration_attempts_prune_to_the_newest_per_app() {
        let (pool, _guard) = file_pool("noite-target-migatt-prune").await;
        for n in 0..5 {
            record_void_migration_attempt(&pool, &format!("migatt_{n}"), &format!("deploy-{n}"))
                .await
                .expect("record");
        }
        let removed = prune_void_migration_attempts(&pool, 2)
            .await
            .expect("prune");
        assert_eq!(removed, 3);
        let mut kept: Vec<String> = sqlx::query_scalar(
            "SELECT attempt_id FROM void_migration_attempt ORDER BY attempt_id ASC",
        )
        .fetch_all(&pool)
        .await
        .expect("kept");
        kept.sort();
        assert_eq!(kept, vec!["migatt_3".to_string(), "migatt_4".to_string()]);
    }

    /// The diverted success path records the serving config and clears the
    /// persisted hold in one transaction: no crash window lands between
    /// them where boot would reactivate the old pins while the row already
    /// names the new config.
    #[tokio::test]
    async fn deployed_config_and_hold_clear_land_together() {
        let pool = memory_pool().await;
        seed_app(&pool, "cfghold").await;
        record_divert_hold(
            &pool,
            "app:cfghold",
            "cfghold",
            None,
            r#"[["w","abc"]]"#,
            "w",
        )
        .await
        .expect("record");
        record_deployed_config_and_clear_hold(
            &pool,
            "cfghold",
            None,
            Some(r#"{"d1":[]}"#),
            "app:cfghold",
        )
        .await
        .expect("record");
        let app = crate::db::get_app(&pool, "cfghold")
            .await
            .expect("read")
            .expect("app");
        assert_eq!(app.deployed_config.as_deref(), Some(r#"{"d1":[]}"#));
        assert!(list_divert_holds(&pool).await.expect("list").is_empty());
    }
}
