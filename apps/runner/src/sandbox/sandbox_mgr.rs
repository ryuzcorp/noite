//! Farol project sandboxes (stack spec §8.2): opt-in, commit-bound container
//! workspaces for one team. Separate from the Void in-fleet `getSandbox()`
//! plane (`crate::sandbox::sandbox`, `void_sandbox_*` config) and from
//! preview/production fleets: a sandbox is never a deploy check and can
//! never promote a commit.
//!
//! ```mermaid
//! stateDiagram-v2
//!   [*] --> Opening: open (policy + opt-in + grant + quotas + image)
//!   Opening --> Active: checkout at SHA materialized
//!   Opening --> Closing: close / reclaim / checkout failed
//!   Active --> Closing: operator close / idle reclamation
//!   Active --> Expired: requested TTL / instance max-lifetime reached
//!   Opening --> Expired: TTL reached before checkout finished
//!   Closing --> Closed: scratch wiped, ports revoked, capacity freed
//!   Expired --> Closed: scratch wiped, ports revoked, capacity freed
//! ```
//!
//! Rules this module enforces:
//!
//! - Disabled by default: every entry refuses while
//!   [`SandboxPolicy::enabled`] is false, even for opted-in projects.
//!   Project opt-in is a row in the existing `instance_setting` kv table
//!   (`farol_sandbox_optin:<project_id>`); only `instance:admin` sets it
//!   (see the `sandbox-policy` route), while use needs the exact
//!   `project:sandbox` scope — never implied by `preview`, `replay`,
//!   `deploy`, or data scopes.
//! - Digest-pinned images only: `name@sha256:<64 hex>` on the instance
//!   allowlist. An empty allowlist opens nothing.
//! - Pinned SHAs only: 40 or 64 hex, never a branch. The checkout the
//!   workspace opens with is recorded on the row and materialized through
//!   the caller-supplied `checkout` step (production passes
//!   [`crate::deploy::source::checkout_worktree`]); a failed checkout closes
//!   the row again, never leaving a half-open workspace.
//! - One guarded writer: [`transition`] moves status only along the
//!   diagram above and reports [`TransitionOutcome::Applied`] / [`Refused`].
//!   Stale async completions are fenced by the row's `generation` through
//!   [`record_activity`], which refuses terminal rows and stale generations
//!   so a finished command can never resurrect a reclaimed workspace.
//! - Read-only first: lookups scope to `(project_id, sandbox_id)` together,
//!   so a sibling project reads its neighbor's workspace as not-found,
//!   never as forbidden-vs-missing oracle output.
//! - No production surface: exec runs with a cleared environment carrying
//!   only the fixed [`exec_env`] (never process env, never tenant secrets);
//!   file transfer cannot escape the workspace dir; port grants are minted
//!   and revoked while the sandbox is live.
//! - Single store: every mutation is one SQLite statement (plus the audit
//!   row the API layer writes). No cross-store atomicity is claimed.
//!
//! [`transition`]: transition
//! [`Refused`]: TransitionOutcome::Refused
//! [`record_activity`]: record_activity
//! [`exec_env`]: exec_env
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::authority::{bearer_digest, mint_bearer};
use crate::config::Config;
use crate::models::{new_id, parse_time};

/// Opt-in key prefix in the existing `instance_setting` kv table. The
/// suffix is the project id; the value is `"1"`.
const OPTIN_PREFIX: &str = "farol_sandbox_optin:";

/// Cap on one exec command (32 KiB): commands are short shell lines, not
/// documents — file transfer carries bulk bytes.
const MAX_COMMAND_BYTES: usize = 32 * 1024;
/// Cap on one transferred file (8 MiB).
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Cap on a whole workspace (256 MiB), enforced by a directory walk on
/// write: sandboxes hold checkouts and scratch, not datasets.
const SCRATCH_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Exec output kept per session (256 KiB, oldest lines dropped first).
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// Exec output lines kept per session.
const MAX_OUTPUT_LINES: usize = 512;
/// Hard bound on one exec's runtime (1 h): the sandbox TTL reclaims the
/// workspace itself; this stops a single runaway first.
const MAX_EXEC_RUNTIME: Duration = Duration::from_secs(3600);
/// Fallback port-grant TTL (1 h) when the open call asks for none.
const DEFAULT_PORT_TTL_S: u64 = 3600;
/// Minimum port-grant TTL (60 s): anything shorter cannot be used before
/// the sweep revokes it.
const MIN_PORT_TTL_S: u64 = 60;

/// Closed lifecycle of one sandbox row. Wire/DB strings are fixed; statuses
/// are never compared as raw strings outside this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxStatus {
    Opening,
    Active,
    Closing,
    Closed,
    Expired,
}

impl SandboxStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opening => "opening",
            Self::Active => "active",
            Self::Closing => "closing",
            Self::Closed => "closed",
            Self::Expired => "expired",
        }
    }

    /// Legal predecessors of `self` as a transition *target*. `Opening` has
    /// none: rows are only ever inserted as `opening`.
    pub fn predecessors(self) -> &'static [SandboxStatus] {
        match self {
            Self::Opening => &[],
            Self::Active => &[Self::Opening],
            Self::Closing => &[Self::Opening, Self::Active],
            Self::Closed => &[Self::Closing, Self::Expired],
            Self::Expired => &[Self::Opening, Self::Active],
        }
    }
}

/// Outcome of a guarded persistence write: either the row moved or the
/// writer refused (wrong predecessor, stale generation, or missing row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    Applied,
    Refused,
}

/// One sandbox row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SandboxRow {
    pub id: String,
    pub project_id: String,
    pub sha: String,
    pub image: String,
    pub status: String,
    pub generation: i64,
    pub requested_ttl_s: i64,
    pub expires_at: String,
    pub last_activity_at: String,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
    pub close_reason: Option<String>,
}

impl SandboxRow {
    pub fn is_live(&self) -> bool {
        matches!(self.status.as_str(), "opening" | "active")
    }
}

/// A sandbox as the API serves it: identity, pins, lifecycle, and lease.
/// Never carries paths, digests, or sibling rows.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SandboxView {
    pub id: String,
    pub project_id: String,
    pub sha: String,
    pub image: String,
    pub status: String,
    pub generation: i64,
    pub requested_ttl_s: i64,
    pub expires_at: String,
    pub last_activity_at: String,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
    pub close_reason: Option<String>,
}

impl From<SandboxRow> for SandboxView {
    fn from(row: SandboxRow) -> Self {
        Self {
            id: row.id,
            project_id: row.project_id,
            sha: row.sha,
            image: row.image,
            status: row.status,
            generation: row.generation,
            requested_ttl_s: row.requested_ttl_s,
            expires_at: row.expires_at,
            last_activity_at: row.last_activity_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
            closed_at: row.closed_at,
            close_reason: row.close_reason,
        }
    }
}

/// What went wrong, in API-shape order. The API layer maps each variant to
/// its status code; messages never carry paths, digests, or store chains.
#[derive(Debug)]
pub enum SandboxError {
    /// Instance policy off. Refuses even opted-in projects.
    Disabled,
    /// Project never opted in (or opt-in removed).
    NotOptedIn,
    /// Caller input refused (bad SHA/image/TTL, traversal, oversize).
    Bad(String),
    /// No such sandbox in this project (covers cross-project rows: a
    /// sibling reads its neighbor as missing, never as forbidden).
    NotFound,
    /// Quotas, state conflicts (exec on a closing sandbox, double close).
    Conflict(String),
    /// Datastore / checkout / process failure. The chain stays in the
    /// runner log; the message is generic.
    Internal(String),
}

/// Open parameters: the exact commit, the digest-pinned image, and an
/// optional shorter-than-default lifetime.
#[derive(Debug, Clone)]
pub struct OpenRequest {
    pub sha: String,
    pub image: String,
    pub ttl_seconds: Option<u64>,
}

/// One minted port grant. `bearer` is shown exactly once, at grant time:
/// only its S256 digest is stored, so it cannot be listed again.
#[derive(Debug)]
pub struct PortGrant {
    pub bearer: String,
    pub expires_at: String,
}

/// One exec/file session snapshot.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExecStatus {
    pub exec_id: String,
    pub sandbox_id: String,
    pub generation: i64,
    pub pty: bool,
    pub done: bool,
    pub cancelled: bool,
    pub exit_code: Option<i32>,
    pub output: String,
    pub truncated: bool,
}

/// One port grant as listed: digest prefix only, never the bearer.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PortView {
    pub port: i64,
    pub expires_at: String,
    pub revoked_at: Option<String>,
    pub digest_prefix: String,
}

/// What one [`SandboxManager::sweep_once`] pass did.
#[derive(Debug, Clone, Default, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SweepReport {
    pub evaluated: u64,
    pub closing: u64,
    pub expired: u64,
    pub closed: u64,
    pub ports_revoked: u64,
    pub stale_images: Vec<String>,
}

/// Why [`decide_reclaim`] reclaims a live row. Checked in this order:
/// absolute ceiling first, then the requested TTL, then idleness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reclaim {
    Idle,
    Ttl,
    MaxLifetime,
}

struct ExecSession {
    exec_id: String,
    sandbox_id: String,
    project_id: String,
    generation: i64,
    pty: bool,
    cancel: tokio::sync::Notify,
    cancelled: AtomicBool,
    output: tokio::sync::Mutex<ExecBuffer>,
    done: AtomicBool,
    exit_code: tokio::sync::Mutex<Option<i32>>,
    truncated: AtomicBool,
}

#[derive(Default)]
struct ExecBuffer {
    lines: VecDeque<String>,
    bytes: usize,
}

impl ExecBuffer {
    fn push(&mut self, chunk: &str) {
        for line in chunk.split_inclusive('\n') {
            self.lines.push_back(line.to_string());
            self.bytes += line.len();
        }
        while self.lines.len() > MAX_OUTPUT_LINES || self.bytes > MAX_OUTPUT_BYTES {
            if let Some(dropped) = self.lines.pop_front() {
                self.bytes = self.bytes.saturating_sub(dropped.len());
            } else {
                break;
            }
        }
    }

    fn joined(&self) -> (String, bool) {
        let truncated = self.lines.len() == MAX_OUTPUT_LINES || self.bytes >= MAX_OUTPUT_BYTES;
        let mut out = String::with_capacity(self.bytes.min(MAX_OUTPUT_BYTES));
        for line in &self.lines {
            out.push_str(line);
        }
        (out, truncated)
    }
}

/// The manager: pool + instance policy + scratch-root derivation. Cheap to
/// build per request; the exec/image tables below are the only
/// cross-request memory and live in process-global maps, fenced by the
/// SQLite row (a restarted runner loses sessions, never sandboxes:
/// unknown exec ids read as not-found and the sweep still reclaims the
/// rows). Request handlers build one from `AppState` via [`manager`].
#[derive(Clone)]
pub struct SandboxManager {
    pool: SqlitePool,
    config: Arc<Config>,
}

/// Live exec sessions, process-wide: every request handler builds its own
/// [`SandboxManager`], so per-manager maps would lose sessions between
/// `start_exec` and `poll_exec`. Keyed by exec id; every read re-checks
/// the calling project, so sessions never cross projects.
static EXECS: std::sync::LazyLock<tokio::sync::Mutex<HashMap<String, Arc<ExecSession>>>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(HashMap::new()));

/// Last-use timestamps by image, process-wide (see `EXECS`).
static IMAGE_LAST_USED: std::sync::LazyLock<tokio::sync::Mutex<HashMap<String, String>>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(HashMap::new()));

/// Cap on retained exec sessions: `start_exec` prunes finished sessions
/// past this many so a busy workspace cannot grow the map forever.
const MAX_RETAINED_EXECS: usize = 1024;

/// Build a manager from request state. The maps stay process-global (see
/// `EXECS`); this only bundles the pool and policy the call needs.
pub fn manager(pool: SqlitePool, config: &Arc<Config>) -> SandboxManager {
    SandboxManager::new(pool, config.clone())
}

impl SandboxManager {
    pub fn new(pool: SqlitePool, config: Arc<Config>) -> Self {
        Self { pool, config }
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Workspace root: `<work_dir>/farol-sandboxes/<sandbox_id>`. One dir
    /// per sandbox; siblings never share a prefix.
    pub fn scratch_path(&self, id: &str) -> PathBuf {
        scratch_root(&self.config).join(id)
    }
}

/// `<work_dir>/farol-sandboxes`.
pub fn scratch_root(config: &Config) -> PathBuf {
    PathBuf::from(&config.work_dir).join("farol-sandboxes")
}

/// `true` for pinned SHAs only: 40 or 64 hex chars, never a branch.
pub fn is_pinned_sha(s: &str) -> bool {
    let s = s.trim();
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn plus_secs(now: &str, secs: u64) -> Option<String> {
    let base = parse_time(now)?;
    let end = base + chrono::Duration::seconds(secs.min(i64::MAX as u64) as i64);
    Some(end.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn internal(context: &str, e: impl std::fmt::Display) -> SandboxError {
    tracing::warn!("sandbox {}: {}", context, e);
    SandboxError::Internal("sandbox store unavailable".to_string())
}

/// Move one row along the lifecycle diagram. Refuses (never partially
/// applies) when the row is missing or its status is not a predecessor of
/// `to`. Entering `closed`/`expired` stamps `closed_at`.
pub async fn transition(
    pool: &SqlitePool,
    id: &str,
    to: SandboxStatus,
    reason: Option<&str>,
    now: &str,
) -> Result<TransitionOutcome, sqlx::Error> {
    let preds: Vec<&str> = to.predecessors().iter().map(|s| s.as_str()).collect();
    if preds.is_empty() {
        return Ok(TransitionOutcome::Refused);
    }
    let placeholders = preds.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    // Audited: the only interpolation is `?` placeholders whose count
    // derives from the closed [`SandboxStatus`] enum — no caller input ever
    // reaches the SQL text; every value travels as a bound parameter.
    let sql = format!(
        "UPDATE sandbox SET status = ?, updated_at = ?, \
         closed_at = CASE WHEN ? IN ('closed', 'expired') THEN COALESCE(closed_at, ?) ELSE closed_at END, \
         close_reason = COALESCE(?, close_reason) \
         WHERE id = ? AND status IN ({})",
        placeholders
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(to.as_str())
        .bind(now)
        .bind(to.as_str())
        .bind(now)
        .bind(reason);
    q = q.bind(id);
    for pred in &preds {
        q = q.bind(pred);
    }
    let done = q.execute(pool).await?.rows_affected();
    Ok(if done == 1 {
        TransitionOutcome::Applied
    } else {
        TransitionOutcome::Refused
    })
}

/// Touch `last_activity_at` on a live row (exec finish, port grant, file
/// transfer). Refuses on terminal rows or a stale generation — activity
/// must never resurrect a reclaimed workspace.
pub async fn record_activity(
    pool: &SqlitePool,
    id: &str,
    generation: Option<i64>,
    now: &str,
) -> Result<TransitionOutcome, sqlx::Error> {
    let mut sql = String::from(
        "UPDATE sandbox SET last_activity_at = ?, updated_at = ? \
         WHERE id = ? AND status IN ('opening', 'active')",
    );
    if generation.is_some() {
        sql.push_str(" AND generation = ?");
    }
    // Audited: the only interpolation above is a fixed `AND generation = ?`
    // fragment toggled by an `Option`, never by caller input; every value
    // travels as a bound parameter.
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(now)
        .bind(now)
        .bind(id);
    if let Some(generation) = generation {
        q = q.bind(generation);
    }
    let done = q.execute(pool).await?.rows_affected();
    Ok(if done == 1 {
        TransitionOutcome::Applied
    } else {
        TransitionOutcome::Refused
    })
}

async fn get_row(pool: &SqlitePool, id: &str) -> Result<Option<SandboxRow>, sqlx::Error> {
    sqlx::query_as::<_, SandboxRow>(
        "SELECT id, project_id, sha, image, status, generation, requested_ttl_s, \
         expires_at, last_activity_at, created_at, updated_at, closed_at, close_reason \
         FROM sandbox WHERE id = ?",
    )
    .bind(id.trim())
    .fetch_optional(pool)
    .await
}

/// Load one sandbox fenced to its project. A row owned by another project
/// reads as missing: cross-project existence is never disclosed.
pub async fn get_in_project(
    pool: &SqlitePool,
    project_id: &str,
    sandbox_id: &str,
) -> Result<Option<SandboxRow>, sqlx::Error> {
    sqlx::query_as::<_, SandboxRow>(
        "SELECT id, project_id, sha, image, status, generation, requested_ttl_s, \
         expires_at, last_activity_at, created_at, updated_at, closed_at, close_reason \
         FROM sandbox WHERE id = ? AND project_id = ?",
    )
    .bind(sandbox_id.trim())
    .bind(project_id)
    .fetch_optional(pool)
    .await
}

fn optin_key(project_id: &str) -> String {
    format!("{}{}", OPTIN_PREFIX, project_id)
}

/// Project opt-in for Farol sandboxes. Stored in the existing
/// `instance_setting` kv table; absent means opted out.
pub async fn project_opt_in(pool: &SqlitePool, project_id: &str) -> Result<bool, sqlx::Error> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM instance_setting WHERE key = ?")
            .bind(optin_key(project_id))
            .fetch_optional(pool)
            .await?;
    Ok(value.as_deref() == Some("1"))
}

/// Set or clear a project's opt-in. Instance-admin only (enforced by the
/// route, not here).
pub async fn set_project_opt_in(
    pool: &SqlitePool,
    project_id: &str,
    enabled: bool,
) -> Result<(), sqlx::Error> {
    if enabled {
        sqlx::query("INSERT OR REPLACE INTO instance_setting (key, value) VALUES (?, '1')")
            .bind(optin_key(project_id))
            .execute(pool)
            .await?;
    } else {
        sqlx::query("DELETE FROM instance_setting WHERE key = ?")
            .bind(optin_key(project_id))
            .execute(pool)
            .await?;
    }
    Ok(())
}

async fn live_counts(pool: &SqlitePool, project_id: &str) -> Result<(u32, u32), sqlx::Error> {
    let mine: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sandbox WHERE project_id = ? AND status IN ('opening', 'active')",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await?;
    let total: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sandbox WHERE status IN ('opening', 'active')")
            .fetch_one(pool)
            .await?;
    Ok((mine.max(0) as u32, total.max(0) as u32))
}

/// Fixed exec environment: `env_clear` plus exactly these. Process env —
/// and with it every runner secret, tenant credential, and proxy config —
/// never crosses into a workspace command.
pub fn exec_env(scratch: &Path, sandbox_id: &str) -> Vec<(String, String)> {
    Vec::from([
        (
            "PATH".to_string(),
            "/usr/local/bin:/usr/bin:/bin".to_string(),
        ),
        ("HOME".to_string(), scratch.to_string_lossy().into_owned()),
        ("NOITE_SANDBOX".to_string(), "1".to_string()),
        ("NOITE_SANDBOX_ID".to_string(), sandbox_id.to_string()),
    ])
}

/// Open a workspace: policy + opt-in + pins + quotas, then the real
/// checkout at the requested SHA into `<scratch>/<id>/repo`.
///
/// `checkout` materializes `req.sha` into the directory it is given
/// (production passes [`crate::deploy::source::checkout_worktree`]); it is
/// a parameter so tests stay hermetic without a git mirror. A failed
/// checkout fully reclaims the row again and refuses — half-open
/// workspaces never exist.
pub async fn open<Fut>(
    mgr: &SandboxManager,
    project_id: &str,
    slug: &str,
    req: OpenRequest,
    now: &str,
    checkout: impl FnOnce(&Path) -> Fut,
) -> Result<SandboxView, SandboxError>
where
    Fut: Future<Output = Result<(), String>>,
{
    let policy = &mgr.config.sandbox_policy;
    if !policy.enabled {
        return Err(SandboxError::Disabled);
    }

    if !project_opt_in(&mgr.pool, project_id)
        .await
        .map_err(|e| internal("opt-in read", e))?
    {
        return Err(SandboxError::NotOptedIn);
    }
    let sha = req.sha.trim().to_lowercase();
    if !is_pinned_sha(&sha) {
        return Err(SandboxError::Bad(
            "sandbox needs a pinned 40 or 64 hex SHA, never a branch".to_string(),
        ));
    }
    let image = req.image.trim().to_string();
    if !policy.image_allowed(&image) {
        return Err(SandboxError::Bad(
            "sandbox image must be a digest-pinned allowlist entry (`name@sha256:<64 hex>`)"
                .to_string(),
        ));
    }
    let ttl = req.ttl_seconds.unwrap_or(policy.ttl_s);
    if ttl == 0 {
        return Err(SandboxError::Bad(
            "sandbox ttl must be >= 1 second".to_string(),
        ));
    }
    if ttl > policy.max_lifetime_s {
        return Err(SandboxError::Bad(format!(
            "sandbox ttl of {}s exceeds the instance ceiling of {}s",
            ttl, policy.max_lifetime_s
        )));
    }
    let (mine, total) = live_counts(&mgr.pool, project_id)
        .await
        .map_err(|e| internal("quota count", e))?;
    if mine >= policy.max_per_project {
        return Err(SandboxError::Conflict(format!(
            "project already holds {} live sandbox(es)",
            mine
        )));
    }
    if total >= policy.max_total {
        return Err(SandboxError::Conflict(format!(
            "install already holds {} live sandbox(es)",
            total
        )));
    }
    let Some(expires_at) = plus_secs(now, ttl) else {
        return Err(SandboxError::Bad(
            "sandbox clock refused the requested ttl".to_string(),
        ));
    };
    let id = new_id();
    sqlx::query(
        "INSERT INTO sandbox (id, project_id, sha, image, status, generation, requested_ttl_s, \
         expires_at, last_activity_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'opening', 1, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(project_id)
    .bind(&sha)
    .bind(&image)
    .bind(ttl.min(i64::MAX as u64) as i64)
    .bind(&expires_at)
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&mgr.pool)
    .await
    .map_err(|e| internal("insert", e))?;
    let dir = mgr.scratch_path(&id);
    let repo = dir.join("repo");
    if let Err(e) = tokio::fs::create_dir_all(&repo).await {
        let _ = transition(
            &mgr.pool,
            &id,
            SandboxStatus::Closing,
            Some("checkout_failed"),
            now,
        )
        .await;
        let _ = reclaim_row(mgr, &id, now).await;
        return Err(internal("scratch create", e));
    }
    let manifest = serde_json::json!({
        "id": id,
        "projectId": project_id,
        "slug": slug,
        "sha": sha,
        "image": image,
    });
    if let Err(e) = tokio::fs::write(
        dir.join("sandbox.json"),
        serde_json::to_string_pretty(&manifest).unwrap_or_default(),
    )
    .await
    {
        let _ = transition(
            &mgr.pool,
            &id,
            SandboxStatus::Closing,
            Some("checkout_failed"),
            now,
        )
        .await;
        let _ = reclaim_row(mgr, &id, now).await;
        return Err(internal("manifest write", e));
    }
    if let Err(checkout_error) = checkout(&repo).await {
        tracing::warn!(
            "sandbox {} checkout of {} failed: {}",
            id,
            sha,
            checkout_error
        );
        let _ = transition(
            &mgr.pool,
            &id,
            SandboxStatus::Closing,
            Some("checkout_failed"),
            now,
        )
        .await;
        let _ = reclaim_row(mgr, &id, now).await;
        return Err(SandboxError::Bad(format!(
            "checkout of {} failed; workspace refused",
            sha
        )));
    }
    {
        let mut images = IMAGE_LAST_USED.lock().await;
        images.insert(image.clone(), now.to_string());
    }
    match transition(&mgr.pool, &id, SandboxStatus::Active, None, now)
        .await
        .map_err(|e| internal("activate", e))?
    {
        TransitionOutcome::Applied => {}
        TransitionOutcome::Refused => {
            let _ = reclaim_row(mgr, &id, now).await;
            return Err(SandboxError::Conflict(
                "sandbox was reclaimed while opening".to_string(),
            ));
        }
    }
    match get_row(&mgr.pool, &id)
        .await
        .map_err(|e| internal("read back", e))?
    {
        Some(row) => Ok(SandboxView::from(row)),
        None => Err(SandboxError::NotFound),
    }
}

/// Close a workspace: `Closing`, kill every exec session, wipe the scratch
/// dir, revoke every port grant, then `Closed`. Cancelling an exec is a
/// different call ([`cancel_exec`]): close always destroys.
pub async fn close(
    mgr: &SandboxManager,
    project_id: &str,
    sandbox_id: &str,
    reason: &str,
    now: &str,
) -> Result<SandboxView, SandboxError> {
    let row = get_in_project(&mgr.pool, project_id, sandbox_id)
        .await
        .map_err(|e| internal("lookup", e))?
        .ok_or(SandboxError::NotFound)?;
    if !row.is_live() {
        return Err(SandboxError::Conflict(format!(
            "sandbox is already {}",
            row.status
        )));
    }
    // Bump the generation first: in-flight exec completions carry the old
    // one and are refused from here on.
    sqlx::query(
        "UPDATE sandbox SET generation = generation + 1, status = 'closing', updated_at = ?, \
         close_reason = COALESCE(close_reason, ?) \
         WHERE id = ? AND status IN ('opening', 'active')",
    )
    .bind(now)
    .bind(reason)
    .bind(&row.id)
    .execute(&mgr.pool)
    .await
    .map_err(|e| internal("close", e))?;
    reclaim_row(mgr, &row.id, now)
        .await
        .map_err(|e| internal("reclaim", e))?;
    match get_row(&mgr.pool, &row.id)
        .await
        .map_err(|e| internal("read back", e))?
    {
        Some(row) => Ok(SandboxView::from(row)),
        None => Err(SandboxError::NotFound),
    }
}

/// Wipe one row's footprint and move it to `Closed`: kill exec sessions,
/// remove the scratch dir, revoke every port grant. Idempotent: safe to
/// run on an already-closed row (the transition refuses, the cleanup
/// still holds).
async fn reclaim_row(
    mgr: &SandboxManager,
    sandbox_id: &str,
    now: &str,
) -> Result<TransitionOutcome, sqlx::Error> {
    kill_sandbox_sessions(mgr, sandbox_id).await;
    let _ = tokio::fs::remove_dir_all(mgr.scratch_path(sandbox_id)).await;
    sqlx::query(
        "UPDATE sandbox_port SET revoked_at = COALESCE(revoked_at, ?) WHERE sandbox_id = ?",
    )
    .bind(now)
    .bind(sandbox_id)
    .execute(&mgr.pool)
    .await?;
    transition(mgr.pool(), sandbox_id, SandboxStatus::Closed, None, now).await
}

/// Signal every session of one sandbox to stop. Notify-only on purpose:
/// the run task owns its child and kills it on the notification, so a
/// concurrent `wait` can never wedge the canceller on a mutex. The sweep
/// prunes the finished sessions afterwards.
async fn kill_sandbox_sessions(_mgr: &SandboxManager, sandbox_id: &str) {
    let sessions: Vec<Arc<ExecSession>> = {
        let execs = EXECS.lock().await;
        execs
            .values()
            .filter(|s| s.sandbox_id == sandbox_id)
            .cloned()
            .collect()
    };
    for session in sessions {
        session.cancelled.store(true, Ordering::SeqCst);
        session.cancel.notify_one();
    }
}

/// Start one command in the workspace. Returns immediately with the exec
/// id; [`poll_exec`] streams the output. The sandbox's generation is
/// captured: completion against a reclaimed row is refused.
pub async fn start_exec(
    mgr: &SandboxManager,
    project_id: &str,
    sandbox_id: &str,
    command: &str,
    pty: bool,
    now: &str,
) -> Result<ExecStatus, SandboxError> {
    if !mgr.config.sandbox_policy.enabled {
        return Err(SandboxError::Disabled);
    }

    let row = get_in_project(&mgr.pool, project_id, sandbox_id)
        .await
        .map_err(|e| internal("lookup", e))?
        .ok_or(SandboxError::NotFound)?;
    if !row.is_live() {
        return Err(SandboxError::Conflict(format!("sandbox is {}", row.status)));
    }
    let command = command.trim();
    if command.is_empty() {
        return Err(SandboxError::Bad(
            "exec command must not be empty".to_string(),
        ));
    }
    if command.len() > MAX_COMMAND_BYTES {
        return Err(SandboxError::Bad(format!(
            "exec command is {} bytes, max is {}",
            command.len(),
            MAX_COMMAND_BYTES
        )));
    }
    if command.contains('\0') {
        return Err(SandboxError::Bad(
            "exec command must not contain NUL".to_string(),
        ));
    }
    let dir = mgr.scratch_path(&row.id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| internal("scratch create", e))?;
    let exec_id = new_id();
    let session = Arc::new(ExecSession {
        exec_id: exec_id.clone(),
        sandbox_id: row.id.clone(),
        project_id: project_id.to_string(),
        generation: row.generation,
        pty,
        cancel: tokio::sync::Notify::new(),
        cancelled: AtomicBool::new(false),
        output: tokio::sync::Mutex::new(ExecBuffer::default()),
        done: AtomicBool::new(false),
        exit_code: tokio::sync::Mutex::new(None),
        truncated: AtomicBool::new(false),
    });
    {
        let mut execs = EXECS.lock().await;
        // Bound the map: finished sessions past the cap are dropped (their
        // rows stay queryable; only the live tail is kept in memory).
        if execs.len() >= MAX_RETAINED_EXECS {
            execs.retain(|_, s| !s.done.load(Ordering::SeqCst));
        }
        execs.insert(exec_id.clone(), session.clone());
    }
    let pool = mgr.pool.clone();
    let scratch = dir.clone();
    let command = command.to_string();
    let sandbox_id_owned = row.id.clone();
    let now_owned = now.to_string();
    let task_session = session.clone();
    tokio::spawn(async move {
        run_exec_command(
            &pool,
            &task_session,
            &scratch,
            &command,
            &sandbox_id_owned,
            &now_owned,
        )
        .await;
    });
    Ok(snapshot_session(&session).await)
}

/// Poll one exec session. Scoped to the calling project: a sibling's exec
/// id reads as not-found.
pub async fn poll_exec(
    _mgr: &SandboxManager,
    project_id: &str,
    exec_id: &str,
) -> Result<ExecStatus, SandboxError> {
    let session = {
        let execs = EXECS.lock().await;
        execs.get(exec_id.trim()).cloned()
    };
    match session {
        Some(session) if session.project_id == project_id => Ok(snapshot_session(&session).await),
        _ => Err(SandboxError::NotFound),
    }
}

/// Cancel one exec session without touching the sandbox: the child dies,
/// the workspace stays live. Cancelling a finished exec returns its final
/// status; cancelling twice is harmless.
pub async fn cancel_exec(
    _mgr: &SandboxManager,
    project_id: &str,
    exec_id: &str,
) -> Result<ExecStatus, SandboxError> {
    let session = {
        let execs = EXECS.lock().await;
        execs.get(exec_id.trim()).cloned()
    };
    let session = match session {
        Some(session) if session.project_id == project_id => session,
        _ => return Err(SandboxError::NotFound),
    };
    session.cancelled.store(true, Ordering::SeqCst);
    session.cancel.notify_one();
    Ok(snapshot_session(&session).await)
}

async fn snapshot_session(session: &ExecSession) -> ExecStatus {
    let output = session.output.lock().await;
    let (text, truncated) = output.joined();
    drop(output);
    ExecStatus {
        exec_id: session.exec_id.clone(),
        sandbox_id: session.sandbox_id.clone(),
        generation: session.generation,
        pty: session.pty,
        done: session.done.load(Ordering::SeqCst),
        cancelled: session.cancelled.load(Ordering::SeqCst),
        exit_code: *session.exit_code.lock().await,
        output: text,
        truncated: truncated || session.truncated.load(Ordering::SeqCst),
    }
}

async fn run_exec_command(
    pool: &SqlitePool,
    session: &Arc<ExecSession>,
    scratch: &Path,
    command: &str,
    sandbox_id: &str,
    now: &str,
) {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(scratch)
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in exec_env(scratch, sandbox_id) {
        cmd.env(key, value);
    }
    // Its own process group (pgid == pid): one killpg takes `sh` and every
    // grandchild it forked, so no orphan can keep the exec pipes open.
    // See `kill_tree` at the cancel/timeout arms below.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.as_std_mut().process_group(0);
    }
    let mut child = match cmd.kill_on_drop(true).spawn() {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!("sandbox {} exec spawn failed: {}", sandbox_id, e);
            let mut output = session.output.lock().await;
            output.push("exec spawn failed\n");
            drop(output);
            session.done.store(true, Ordering::SeqCst);
            return;
        }
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let pump = |pipe: Option<tokio::process::ChildStdout>, session: Arc<ExecSession>| async move {
        use tokio::io::AsyncReadExt as _;
        let mut pipe = pipe;
        let mut buf = vec![0u8; 8192];
        while let Some(reader) = pipe.as_mut() {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let mut output = session.output.lock().await;
                    output.push(&text);
                    if output.bytes >= MAX_OUTPUT_BYTES {
                        session.truncated.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
    };
    let stdout_session = session.clone();
    let stderr_session = session.clone();
    let pump_err = async move {
        use tokio::io::AsyncReadExt as _;
        let mut pipe = stderr;
        let mut buf = vec![0u8; 8192];
        while let Some(reader) = pipe.as_mut() {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let mut output = stderr_session.output.lock().await;
                    output.push(&text);
                    if output.bytes >= MAX_OUTPUT_BYTES {
                        stderr_session.truncated.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
    };
    let stdout_task = tokio::spawn(pump(stdout, stdout_session));
    let stderr_task = tokio::spawn(pump_err);

    // The run task owns the child outright: cancelling only signals, so a
    // concurrent `wait` can never wedge the canceller on a mutex.
    let mut child = child;
    let status = tokio::select! {
        biased;
        _ = session.cancel.notified() => {
            kill_tree(&mut child);
            child.wait().await.ok()
        }
        status = child.wait() => status.ok(),
        _ = tokio::time::sleep(MAX_EXEC_RUNTIME) => {
            session.cancelled.store(true, Ordering::SeqCst);
            kill_tree(&mut child);
            child.wait().await.ok()
        }
    };
    let _ = tokio::join!(stdout_task, stderr_task);
    if let Some(status) = status {
        *session.exit_code.lock().await = status.code();
    }
    // A cancel that arrived after natural exit still marks the session:
    // the kill is a no-op, the flag tells the truth about intent.
    session.done.store(true, Ordering::SeqCst);
    // Activity keeps the workspace alive; a stale generation (the sandbox
    // was closed and its generation bumped underneath) refuses silently —
    // a finished command must never resurrect a reclaimed workspace.
    let _ = record_activity(pool, sandbox_id, Some(session.generation), now).await;
}

/// SIGKILL the whole exec tree. The child leads its own process group
/// (`process_group(0)` at spawn, so pgid == pid): one `killpg` reaps
/// `sh` and every grandchild it forked. Killing the leader alone
/// orphans grandchildren that keep the stdout/stderr pipes open — the
/// pumps never see EOF and the session never settles (the
/// `cancel_kills_the_whole_process_tree` regression). ESRCH (group
/// already gone) is fine; the `wait` at the call site reaps the leader
/// either way.
#[cfg(unix)]
fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        crate::host::exec::kill_group(pid);
    }
}

#[cfg(not(unix))]
fn kill_tree(child: &mut tokio::process::Child) {
    let _ = child.start_kill();
}

/// Workspace bytes below `root`, walked from held directory descriptors: no
/// component is followed (a planted link is skipped, never counted into the
/// quota or diverted through), fifos and sockets contribute nothing, and a
/// swap past the listing still meets the no-follow open. Skips what it
/// cannot open, like the path walk before it.
fn dir_size(root: &Path) -> u64 {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let mut total = 0u64;
    let root_c = match CString::new(root.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return 0,
    };
    // SAFETY: `root_c` is a valid NUL-terminated C string; the returned fd
    // is owned by the File below and closed on drop.
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return 0;
    }
    // SAFETY: `root_fd` is a fresh, owned descriptor.
    let mut stack = vec![unsafe { std::fs::File::from_raw_fd(root_fd) }];
    while let Some(dir) = stack.pop() {
        // The listing names entries; every open below is relative to the
        // held descriptor with `O_NOFOLLOW`, so only this directory's own
        // entries are ever stat'ed.
        let via = format!("/proc/self/fd/{}", dir.as_raw_fd());
        let entries = match std::fs::read_dir(&via) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let name = match CString::new(entry.file_name().as_bytes()) {
                Ok(name) => name,
                Err(_) => continue,
            };
            // SAFETY: `dir` holds an open directory descriptor and `name`
            // is a single valid NUL-terminated C path component.
            // `O_NONBLOCK` so a fifo entry cannot hang the walk; `fstat`
            // below refuses everything but files and directories.
            let fd = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                continue;
            }
            // SAFETY: `fd` is a fresh, owned descriptor.
            let file = unsafe { std::fs::File::from_raw_fd(fd) };
            let meta = match file.metadata() {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            if meta.is_dir() {
                stack.push(file);
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Write a file into the workspace (`repo/`-relative or any contained
/// relative path). Enforces the per-file and workspace caps before
/// writing; the row's activity is touched on success.
pub async fn write_file(
    mgr: &SandboxManager,
    project_id: &str,
    sandbox_id: &str,
    rel: &str,
    bytes: &[u8],
    now: &str,
) -> Result<u64, SandboxError> {
    if !mgr.config.sandbox_policy.enabled {
        return Err(SandboxError::Disabled);
    }

    let row = get_in_project(&mgr.pool, project_id, sandbox_id)
        .await
        .map_err(|e| internal("lookup", e))?
        .ok_or(SandboxError::NotFound)?;
    if !row.is_live() {
        return Err(SandboxError::Conflict(format!("sandbox is {}", row.status)));
    }
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(SandboxError::Bad(format!(
            "file is {} bytes, max is {}",
            bytes.len(),
            MAX_FILE_BYTES
        )));
    }
    let root = mgr.scratch_path(&row.id);
    // Strict fd-based write (see `write_tenant_file`): parents open without
    // following links and are created where missing, and the final
    // component never follows a planted link out of the workspace. A live
    // exec racing the call meets the same descriptors, not the path.
    let current = dir_size(&root);
    if current.saturating_add(bytes.len() as u64) > SCRATCH_MAX_BYTES {
        return Err(SandboxError::Conflict(
            "workspace is full; close the sandbox or remove files".to_string(),
        ));
    }
    use crate::deploy::tenant_read::TenantReadError;
    match crate::deploy::tenant_read::write_tenant_file(
        &root,
        rel.trim(),
        bytes,
        MAX_FILE_BYTES as usize,
    ) {
        Ok(()) => {}
        Err(
            TenantReadError::Missing { .. }
            | TenantReadError::EscapesProject { .. }
            | TenantReadError::InvalidUtf8 { .. },
        ) => {
            return Err(SandboxError::Bad(
                "file path must be a contained relative path".to_string(),
            ));
        }
        Err(TenantReadError::Symlink { .. }) => {
            return Err(SandboxError::Bad(
                "file path resolves through a symlink".to_string(),
            ));
        }
        Err(TenantReadError::NotRegularFile { .. }) => {
            return Err(SandboxError::Bad("path is not a regular file".to_string()));
        }
        Err(TenantReadError::TooLarge { .. }) => {
            return Err(SandboxError::Bad(format!(
                "file is {} bytes, max is {}",
                bytes.len(),
                MAX_FILE_BYTES
            )));
        }
        Err(TenantReadError::Unreadable { .. }) => {
            return Err(internal("write", "workspace file unreadable"));
        }
    }
    let _ = record_activity(&mgr.pool, &row.id, None, now).await;
    Ok(bytes.len() as u64)
}

/// Read a file back out of the workspace. Same containment fence as
/// [`write_file`]; symlinks are never followed (they resolve outside the
/// read and fail closed).
pub async fn read_file(
    mgr: &SandboxManager,
    project_id: &str,
    sandbox_id: &str,
    rel: &str,
) -> Result<Vec<u8>, SandboxError> {
    if !mgr.config.sandbox_policy.enabled {
        return Err(SandboxError::Disabled);
    }

    let row = get_in_project(&mgr.pool, project_id, sandbox_id)
        .await
        .map_err(|e| internal("lookup", e))?
        .ok_or(SandboxError::NotFound)?;
    if !row.is_live() {
        return Err(SandboxError::Conflict(format!("sandbox is {}", row.status)));
    }
    let root = mgr.scratch_path(&row.id);
    // Strict fd-based read (see `read_tenant_bytes`): no link in any
    // component is followed, the open never blocks on a fifo, and the
    // workspace cap bounds the read. A missing file reads as not-found; a
    // refusal is a visible Bad naming the reason, never file bytes.
    use crate::deploy::tenant_read::TenantReadError;
    match crate::deploy::tenant_read::read_tenant_bytes(&root, rel.trim(), MAX_FILE_BYTES as usize)
    {
        Ok(bytes) => Ok(bytes),
        Err(TenantReadError::Missing { .. }) => Err(SandboxError::NotFound),
        Err(TenantReadError::EscapesProject { .. } | TenantReadError::InvalidUtf8 { .. }) => Err(
            SandboxError::Bad("file path must be a contained relative path".to_string()),
        ),
        Err(TenantReadError::Symlink { .. }) => {
            Err(SandboxError::Bad("file is a symlink".to_string()))
        }
        Err(TenantReadError::NotRegularFile { .. }) => {
            Err(SandboxError::Bad("file is not a regular file".to_string()))
        }
        Err(TenantReadError::TooLarge { .. }) => Err(SandboxError::Bad(format!(
            "file is over the {} byte limit",
            MAX_FILE_BYTES
        ))),
        Err(TenantReadError::Unreadable { .. }) => {
            Err(internal("read", "workspace file unreadable"))
        }
    }
}

/// Mint an authenticated per-port grant. The bearer is shown once, in the
/// return value; only its S256 digest is stored. Re-granting a port
/// rotates it (the old bearer dies with the row replace). Grants never
/// outlive the sandbox: TTLs clamp to the row's remaining life, and the
/// sweep revokes every grant once the sandbox leaves `opening`/`active`.
pub async fn grant_port(
    mgr: &SandboxManager,
    project_id: &str,
    sandbox_id: &str,
    port: u16,
    ttl_seconds: Option<u64>,
    now: &str,
) -> Result<PortGrant, SandboxError> {
    if !mgr.config.sandbox_policy.enabled {
        return Err(SandboxError::Disabled);
    }

    if port == 0 {
        return Err(SandboxError::Bad("port must be 1-65535".to_string()));
    }
    let row = get_in_project(&mgr.pool, project_id, sandbox_id)
        .await
        .map_err(|e| internal("lookup", e))?
        .ok_or(SandboxError::NotFound)?;
    if !row.is_live() {
        return Err(SandboxError::Conflict(format!("sandbox is {}", row.status)));
    }
    let ttl = ttl_seconds.unwrap_or(DEFAULT_PORT_TTL_S);
    if ttl < MIN_PORT_TTL_S {
        return Err(SandboxError::Bad(format!(
            "port grant ttl must be >= {}s",
            MIN_PORT_TTL_S
        )));
    }
    let now_t = parse_time(now).ok_or_else(|| SandboxError::Bad("clock refused".to_string()))?;
    let end_t = parse_time(&row.expires_at).ok_or_else(|| internal("expiry parse", "row"))?;
    let remaining = end_t.signed_duration_since(now_t).num_seconds().max(0) as u64;
    if remaining < MIN_PORT_TTL_S {
        return Err(SandboxError::Conflict(
            "sandbox expires before any usable port grant".to_string(),
        ));
    }
    let ttl = ttl.min(remaining);
    let Some(expires_at) = plus_secs(now, ttl) else {
        return Err(SandboxError::Bad("clock refused the port ttl".to_string()));
    };
    let bearer = mint_bearer();
    let digest = bearer_digest(&bearer);
    sqlx::query(
        "INSERT OR REPLACE INTO sandbox_port (sandbox_id, port, grant_digest, expires_at, revoked_at, created_at) \
         VALUES (?, ?, ?, ?, NULL, ?)",
    )
    .bind(&row.id)
    .bind(i64::from(port))
    .bind(&digest)
    .bind(&expires_at)
    .bind(now)
    .execute(&mgr.pool)
    .await
    .map_err(|e| internal("grant insert", e))?;
    let _ = record_activity(&mgr.pool, &row.id, None, now).await;
    Ok(PortGrant { bearer, expires_at })
}

/// Revoke one port grant now. The bearer dies immediately; the row keeps
/// its `revoked_at` for audit.
pub async fn revoke_port(
    mgr: &SandboxManager,
    project_id: &str,
    sandbox_id: &str,
    port: u16,
    now: &str,
) -> Result<(), SandboxError> {
    let row = get_in_project(&mgr.pool, project_id, sandbox_id)
        .await
        .map_err(|e| internal("lookup", e))?
        .ok_or(SandboxError::NotFound)?;
    let done = sqlx::query(
        "UPDATE sandbox_port SET revoked_at = COALESCE(revoked_at, ?) \
         WHERE sandbox_id = ? AND port = ? AND revoked_at IS NULL",
    )
    .bind(now)
    .bind(&row.id)
    .bind(i64::from(port))
    .execute(&mgr.pool)
    .await
    .map_err(|e| internal("revoke", e))?
    .rows_affected();
    if done == 0 {
        return Err(SandboxError::NotFound);
    }
    Ok(())
}

/// List a sandbox's port grants: digests as prefixes only, never bearers
/// (the bearer left the runner at grant time and is unrecoverable).
pub async fn list_ports(
    mgr: &SandboxManager,
    project_id: &str,
    sandbox_id: &str,
) -> Result<Vec<PortView>, SandboxError> {
    let row = get_in_project(&mgr.pool, project_id, sandbox_id)
        .await
        .map_err(|e| internal("lookup", e))?
        .ok_or(SandboxError::NotFound)?;
    let rows: Vec<(i64, String, Option<String>, String)> = sqlx::query_as(
        "SELECT port, expires_at, revoked_at, grant_digest FROM sandbox_port \
         WHERE sandbox_id = ? ORDER BY port",
    )
    .bind(&row.id)
    .fetch_all(&mgr.pool)
    .await
    .map_err(|e| internal("port list", e))?;
    Ok(rows
        .into_iter()
        .map(|(port, expires_at, revoked_at, digest)| PortView {
            port,
            expires_at,
            revoked_at,
            digest_prefix: digest.chars().take(12).collect(),
        })
        .collect())
}

/// Pure reclamation decision for one live row at `now`: the absolute
/// ceiling first, then the requested TTL, then idleness. Returns `None`
/// when the row stays live, or when the clock inputs do not parse
/// (fail-closed: a broken clock keeps rows, never reclaims them).
pub fn decide_reclaim(
    row: &SandboxRow,
    idle_timeout_s: u64,
    max_lifetime_s: u64,
    now: &str,
) -> Option<Reclaim> {
    let now_t: DateTime<Utc> = parse_time(now)?;
    let created: DateTime<Utc> = parse_time(&row.created_at)?;
    let max_deadline =
        created + chrono::Duration::seconds(max_lifetime_s.min(i64::MAX as u64) as i64);
    if now_t >= max_deadline {
        return Some(Reclaim::MaxLifetime);
    }
    let expires: DateTime<Utc> = parse_time(&row.expires_at)?;
    if now_t >= expires {
        return Some(Reclaim::Ttl);
    }
    let last: DateTime<Utc> = parse_time(&row.last_activity_at)?;
    if now_t.signed_duration_since(last).num_seconds() >= idle_timeout_s.min(i64::MAX as u64) as i64
    {
        return Some(Reclaim::Idle);
    }
    None
}

/// Pure image-GC selector: `(image, last_used)` pairs idle past the
/// threshold at `now`. The sweep feeds it from the manager's last-use
/// table and prunes hits; the engine lane removes the images.
pub fn select_stale_images<'a>(
    usage: &[(&'a str, &'a str)],
    idle_s: u64,
    now: &str,
) -> Vec<&'a str> {
    let Some(now_t) = parse_time(now) else {
        return Vec::new();
    };
    usage
        .iter()
        .filter_map(|(image, last)| {
            let last_t = parse_time(last)?;
            let idle_for = now_t.signed_duration_since(last_t).num_seconds();
            (idle_for >= idle_s.min(i64::MAX as u64) as i64).then_some(*image)
        })
        .collect()
}

/// One maintenance pass: reclaim idle/TTL/max-lifetime rows, revoke
/// expired port grants, prune the image last-use table. Takes `now`
/// explicitly so tests drive it without a clock.
///
/// When the instance policy is off, every live row is reclaimed
/// (`policy_disabled`): disabling the policy never strands workspaces.
pub async fn sweep_once(mgr: &SandboxManager, now: &str) -> Result<SweepReport, sqlx::Error> {
    let policy = &mgr.config.sandbox_policy;
    let mut report = SweepReport::default();
    let rows: Vec<SandboxRow> = sqlx::query_as(
        "SELECT id, project_id, sha, image, status, generation, requested_ttl_s, \
         expires_at, last_activity_at, created_at, updated_at, closed_at, close_reason \
         FROM sandbox WHERE status IN ('opening', 'active')",
    )
    .fetch_all(&mgr.pool)
    .await?;
    report.evaluated = rows.len() as u64;
    for row in &rows {
        if !policy.enabled {
            let _ = transition(
                &mgr.pool,
                &row.id,
                SandboxStatus::Closing,
                Some("policy_disabled"),
                now,
            )
            .await;
            report.closing += 1;
            continue;
        }
        match decide_reclaim(row, policy.idle_timeout_s, policy.max_lifetime_s, now) {
            None => {}
            Some(Reclaim::Idle) => {
                let _ = transition(
                    &mgr.pool,
                    &row.id,
                    SandboxStatus::Closing,
                    Some("idle"),
                    now,
                )
                .await;
                report.closing += 1;
            }
            Some(Reclaim::Ttl) => {
                let _ =
                    transition(&mgr.pool, &row.id, SandboxStatus::Expired, Some("ttl"), now).await;
                report.expired += 1;
            }
            Some(Reclaim::MaxLifetime) => {
                let _ = transition(
                    &mgr.pool,
                    &row.id,
                    SandboxStatus::Expired,
                    Some("max_lifetime"),
                    now,
                )
                .await;
                report.expired += 1;
            }
        }
    }
    let terminal: Vec<SandboxRow> = sqlx::query_as(
        "SELECT id, project_id, sha, image, status, generation, requested_ttl_s, \
         expires_at, last_activity_at, created_at, updated_at, closed_at, close_reason \
         FROM sandbox WHERE status IN ('closing', 'expired')",
    )
    .fetch_all(&mgr.pool)
    .await?;
    for row in &terminal {
        if reclaim_row(mgr, &row.id, now).await?.is_applied() {
            report.closed += 1;
        }
    }
    let revoked = sqlx::query(
        "UPDATE sandbox_port SET revoked_at = COALESCE(revoked_at, ?) \
         WHERE revoked_at IS NULL AND (expires_at <= ? OR sandbox_id IN \
         (SELECT id FROM sandbox WHERE status IN ('closing', 'closed', 'expired')))",
    )
    .bind(now)
    .bind(now)
    .execute(&mgr.pool)
    .await?
    .rows_affected();
    report.ports_revoked = revoked;
    {
        let mut images = IMAGE_LAST_USED.lock().await;
        let usage: Vec<(String, String)> = images
            .iter()
            .map(|(image, last)| (image.clone(), last.clone()))
            .collect();
        let borrowed: Vec<(&str, &str)> = usage
            .iter()
            .map(|(image, last)| (image.as_str(), last.as_str()))
            .collect();
        let stale = select_stale_images(&borrowed, policy.idle_timeout_s, now);
        let stale_set: std::collections::HashSet<&str> = stale.iter().copied().collect();
        images.retain(|image, _| !stale_set.contains(image.as_str()));
        report.stale_images = stale.into_iter().map(str::to_string).collect();
    }
    // Finished sessions of non-live sandboxes leave the map: their final
    // snapshot was already served, and the row will not run again.
    {
        let terminal: Vec<String> =
            sqlx::query_scalar("SELECT id FROM sandbox WHERE status IN ('closed', 'expired')")
                .fetch_all(&mgr.pool)
                .await?;
        let terminals: std::collections::HashSet<String> = terminal.into_iter().collect();
        let mut execs = EXECS.lock().await;
        execs.retain(|_, s| !(s.done.load(Ordering::SeqCst) && terminals.contains(&s.sandbox_id)));
    }
    Ok(report)
}

impl TransitionOutcome {
    pub fn is_applied(self) -> bool {
        matches!(self, Self::Applied)
    }
}

/// Maintenance loop for parent wiring: ticks [`sweep_once`] on `interval`
/// with the live clock. The parent owns shutdown — abort the handle.
/// Exposed (with [`router_handle`] in the API module) so `main.rs` stays
/// the only file that needs an `#[allow]` + `REMAINDER` for the spawn
/// call itself.
pub fn spawn_maintenance(mgr: SandboxManager, interval: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let now = crate::models::now_iso();
            if let Err(e) = sweep_once(&mgr, &now).await {
                tracing::warn!("sandbox sweep failed: {}", e);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    const POLICY_IMAGE: &str = "registry.example/work@sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(include_str!("../../schema.sql"))
            .execute(&pool)
            .await
            .expect("base schema");
        crate::db::ensure_boot_schema(&pool)
            .await
            .expect("boot schema");
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .expect("fk");
        pool
    }

    fn test_config(work: &Path) -> Arc<Config> {
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = work.to_string_lossy().into_owned();
        cfg.sandbox_policy.enabled = true;
        cfg.sandbox_policy.allowed_images = Vec::from([POLICY_IMAGE.to_string()]);
        Arc::new(cfg)
    }

    fn scratch_case(name: &str) -> crate::testutil::TempDir {
        crate::testutil::TempDir::new(name)
    }

    async fn seed_app(pool: &SqlitePool, slug: &str) -> String {
        let id = new_id();
        let now = "2026-12-04T00:00:00.000Z";
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(slug)
        .bind(slug)
        .bind(format!("{}.localhost", slug))
        .bind(format!("git/{}", slug))
        .bind(format!("fleets/{}", slug))
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .expect("seed app");
        id
    }

    async fn test_mgr(pool: SqlitePool, dir: &Path) -> SandboxManager {
        SandboxManager::new(pool, test_config(dir))
    }

    fn open_req() -> OpenRequest {
        OpenRequest {
            sha: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".to_string(),
            image: POLICY_IMAGE.to_string(),
            ttl_seconds: None,
        }
    }

    /// A checkout stand-in that materializes `files` into the worktree dir.
    /// A macro (not a fn): the closure's type is unnameable, so only
    /// expansion at the call site satisfies `open`'s generic bound.
    macro_rules! fake_checkout {
        ($files:expr) => {{
            let files: &[(&str, &str)] = $files;
            let owned: Vec<(String, String)> = files
                .iter()
                .map(|(name, body)| ((*name).to_string(), (*body).to_string()))
                .collect();
            move |dest: &Path| {
                let dest = dest.to_path_buf();
                async move {
                    for (name, body) in &owned {
                        tokio::fs::write(dest.join(name), body)
                            .await
                            .map_err(|e| format!("write: {}", e))?;
                    }
                    Ok(())
                }
            }
        }};
    }

    /// The transition table: every legal move applies, everything else
    /// refuses — including `opening` as a target (rows are only inserted
    /// opening) and moves out of terminal states.
    #[tokio::test]
    async fn transition_table_is_closed() {
        let pool = test_pool().await;
        let project = seed_app(&pool, "transition-app").await;
        let now = "2026-12-04T00:00:00.000Z";
        let insert = |id: &str, status: &str| {
            let pool = pool.clone();
            let project = project.clone();
            let id = id.to_string();
            let status = status.to_string();
            async move {
                sqlx::query(
                    "INSERT INTO sandbox (id, project_id, sha, image, status, requested_ttl_s, \
                     expires_at, last_activity_at, created_at, updated_at) \
                     VALUES (?, ?, 'aabbcc', 'img', ?, 60, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(&project)
                .bind(&status)
                .bind(now)
                .bind(now)
                .bind(now)
                .bind(now)
                .execute(&pool)
                .await
                .expect("insert row");
                id
            }
        };
        let legal: &[(&str, SandboxStatus, SandboxStatus)] = &[
            ("opening", SandboxStatus::Opening, SandboxStatus::Active),
            ("opening", SandboxStatus::Opening, SandboxStatus::Closing),
            ("opening", SandboxStatus::Opening, SandboxStatus::Expired),
            ("active", SandboxStatus::Active, SandboxStatus::Closing),
            ("active", SandboxStatus::Active, SandboxStatus::Expired),
            ("closing", SandboxStatus::Closing, SandboxStatus::Closed),
            ("expired", SandboxStatus::Expired, SandboxStatus::Closed),
        ];
        for (from, _, to) in legal {
            let id = insert(&new_id(), from).await;
            let out = transition(&pool, &id, *to, Some("test"), now)
                .await
                .expect("transition");
            assert_eq!(out, TransitionOutcome::Applied, "from {} to {:?}", from, to);
        }
        let refused: &[(&str, SandboxStatus)] = &[
            ("opening", SandboxStatus::Opening),
            ("opening", SandboxStatus::Closed),
            ("active", SandboxStatus::Active),
            ("active", SandboxStatus::Opening),
            ("active", SandboxStatus::Closed),
            ("closing", SandboxStatus::Closing),
            ("closing", SandboxStatus::Active),
            ("closing", SandboxStatus::Expired),
            ("closed", SandboxStatus::Closing),
            ("closed", SandboxStatus::Active),
            ("expired", SandboxStatus::Closing),
            ("expired", SandboxStatus::Active),
        ];
        for (from, to) in refused {
            let id = insert(&new_id(), from).await;
            let out = transition(&pool, &id, *to, Some("test"), now)
                .await
                .expect("transition");
            assert_eq!(out, TransitionOutcome::Refused, "from {} to {:?}", from, to);
        }
        let missing = transition(&pool, &new_id(), SandboxStatus::Closing, None, now)
            .await
            .expect("missing row");
        assert_eq!(missing, TransitionOutcome::Refused);
    }

    /// Generation fencing on activity: a completion carrying a stale
    /// generation is refused, the current one applies, and terminal rows
    /// never record activity — nothing resurrects a reclaimed workspace.
    #[tokio::test]
    async fn stale_generations_are_refused() {
        let pool = test_pool().await;
        let project = seed_app(&pool, "stale-app").await;
        let now = "2026-12-04T00:00:00.000Z";
        let id = new_id();
        sqlx::query(
            "INSERT INTO sandbox (id, project_id, sha, image, status, generation, requested_ttl_s, \
             expires_at, last_activity_at, created_at, updated_at) \
             VALUES (?, ?, 'aa', 'img', 'active', 3, 60, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&project)
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("insert");
        let stale = record_activity(&pool, &id, Some(2), now)
            .await
            .expect("stale activity");
        assert_eq!(stale, TransitionOutcome::Refused);
        let fresh = record_activity(&pool, &id, Some(3), now)
            .await
            .expect("fresh activity");
        assert_eq!(fresh, TransitionOutcome::Applied);
        // Close the row, then prove terminal rows never record activity.
        let closed = transition(&pool, &id, SandboxStatus::Closing, Some("op"), now)
            .await
            .expect("close");
        assert_eq!(closed, TransitionOutcome::Applied);
        // Terminal rows never record activity: nothing resurrects them.
        let dead = record_activity(&pool, &id, None, now)
            .await
            .expect("terminal activity");
        assert_eq!(dead, TransitionOutcome::Refused);
    }

    /// Disabled policy refuses everything, even for opted-in projects.
    #[tokio::test]
    async fn disabled_policy_refuses() {
        let dir = scratch_case("noite-sandbox-disabled");
        let pool = test_pool().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = dir.path().to_string_lossy().into_owned();
        let mgr = SandboxManager::new(pool.clone(), Arc::new(cfg));
        let project = seed_app(&pool, "disabled-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let err = open(
            &mgr,
            &project,
            "disabled-app",
            open_req(),
            "2026-12-04T00:00:00.000Z",
            fake_checkout!(&[]),
        )
        .await
        .expect_err("disabled must refuse");
        assert!(matches!(err, SandboxError::Disabled));
        let err = start_exec(
            &mgr,
            &project,
            &new_id(),
            "echo hi",
            false,
            "2026-12-04T00:00:00.000Z",
        )
        .await
        .expect_err("disabled exec must refuse");
        assert!(matches!(err, SandboxError::Disabled));
    }

    /// Opt-in is required, and untrusted inputs (branch SHAs, untagged
    /// images, over-ceiling TTLs) are refused before any row exists.
    #[tokio::test]
    async fn open_gates_policy_optin_and_pins() {
        let dir = scratch_case("noite-sandbox-gates");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "gated-app").await;
        let now = "2026-12-04T00:00:00.000Z";
        let err = open(
            &mgr,
            &project,
            "gated-app",
            open_req(),
            now,
            fake_checkout!(&[]),
        )
        .await
        .expect_err("no opt-in must refuse");
        assert!(matches!(err, SandboxError::NotOptedIn));
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        assert!(project_opt_in(&pool, &project).await.expect("read opt-in"));
        let mut branch = open_req();
        branch.sha = "main".to_string();
        let err = open(
            &mgr,
            &project,
            "gated-app",
            branch,
            now,
            fake_checkout!(&[]),
        )
        .await
        .expect_err("branch must refuse");
        assert!(matches!(err, SandboxError::Bad(_)));
        let mut tag = open_req();
        tag.image = "registry.example/work:latest".to_string();
        let err = open(&mgr, &project, "gated-app", tag, now, fake_checkout!(&[]))
            .await
            .expect_err("untagged image must refuse");
        assert!(matches!(err, SandboxError::Bad(_)));
        let mut long = open_req();
        long.ttl_seconds = Some(99_999_999);
        let err = open(&mgr, &project, "gated-app", long, now, fake_checkout!(&[]))
            .await
            .expect_err("over-ceiling ttl must refuse");
        assert!(matches!(err, SandboxError::Bad(_)));
        // Nothing was inserted by any refusal.
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sandbox")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(count, 0);
    }

    /// Happy path: the checkout receives the exact requested SHA, the row
    /// goes active, and the manifest pins it. A failed checkout refuses
    /// without leaving a row behind.
    #[tokio::test]
    async fn open_checks_out_the_requested_sha() {
        let dir = scratch_case("noite-sandbox-open");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "open-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let now = "2026-12-04T00:00:00.000Z";
        let view = open(
            &mgr,
            &project,
            "open-app",
            open_req(),
            now,
            fake_checkout!(&[("hello.txt", "hello")]),
        )
        .await
        .expect("open");
        assert_eq!(view.status, "active");
        assert_eq!(view.project_id, project);
        let body = tokio::fs::read(mgr.scratch_path(&view.id).join("repo").join("hello.txt"))
            .await
            .expect("checked-out file");
        assert_eq!(body, b"hello");
        let failing = open(
            &mgr,
            &project,
            "open-app",
            open_req(),
            now,
            |_: &Path| async { Err::<(), String>("mirror missing rev".to_string()) },
        )
        .await
        .expect_err("failed checkout must refuse");
        assert!(matches!(failing, SandboxError::Bad(_)));
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sandbox WHERE status IN ('opening', 'active')",
        )
        .fetch_one(&pool)
        .await
        .expect("count");
        assert_eq!(count, 1);
    }

    /// Quotas bind per project and per install.
    #[tokio::test]
    async fn quotas_bind() {
        let dir = scratch_case("noite-sandbox-quota");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let a = seed_app(&pool, "quota-a").await;
        let b = seed_app(&pool, "quota-b").await;
        let c = seed_app(&pool, "quota-c").await;
        for project in [&a, &b, &c] {
            set_project_opt_in(&pool, project, true)
                .await
                .expect("opt in");
        }
        let now = "2026-12-04T00:00:00.000Z";
        for _ in 0..2 {
            open(&mgr, &a, "quota-a", open_req(), now, fake_checkout!(&[]))
                .await
                .expect("project quota allows two");
        }
        let err = open(&mgr, &a, "quota-a", open_req(), now, fake_checkout!(&[]))
            .await
            .expect_err("third exceeds per-project quota");
        assert!(matches!(err, SandboxError::Conflict(_)));
        for _ in 0..2 {
            open(&mgr, &b, "quota-b", open_req(), now, fake_checkout!(&[]))
                .await
                .expect("install quota allows four total");
        }
        let err = open(&mgr, &c, "quota-c", open_req(), now, fake_checkout!(&[]))
            .await
            .expect_err("fifth exceeds install quota");
        assert!(matches!(err, SandboxError::Conflict(_)));
    }

    /// Siblings are invisible to each other: every lookup, exec, file, and
    /// port call against another project's workspace reads as not-found.
    #[tokio::test]
    async fn siblings_are_isolated() {
        let dir = scratch_case("noite-sandbox-siblings");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let a = seed_app(&pool, "sib-a").await;
        let b = seed_app(&pool, "sib-b").await;
        for project in [&a, &b] {
            set_project_opt_in(&pool, project, true)
                .await
                .expect("opt in");
        }
        let now = "2026-12-04T00:00:00.000Z";
        let view = open(&mgr, &a, "sib-a", open_req(), now, fake_checkout!(&[]))
            .await
            .expect("open");
        assert!(get_in_project(&pool, &b, &view.id)
            .await
            .expect("lookup")
            .is_none());
        let err = start_exec(&mgr, &b, &view.id, "echo hi", false, now)
            .await
            .expect_err("sibling exec");
        assert!(matches!(err, SandboxError::NotFound));
        let err = write_file(&mgr, &b, &view.id, "evil.txt", b"x", now)
            .await
            .expect_err("sibling write");
        assert!(matches!(err, SandboxError::NotFound));
        let err = read_file(&mgr, &b, &view.id, "sandbox.json")
            .await
            .expect_err("sibling read");
        assert!(matches!(err, SandboxError::NotFound));
        let err = grant_port(&mgr, &b, &view.id, 3000, None, now)
            .await
            .expect_err("sibling port grant");
        assert!(matches!(err, SandboxError::NotFound));
        let err = poll_exec(&mgr, &b, &new_id())
            .await
            .expect_err("unknown exec");
        assert!(matches!(err, SandboxError::NotFound));
    }

    /// File transfer stays inside the workspace: `..`, absolute paths, and
    /// empty paths are refused, and same-named files in two sandboxes do
    /// not meet.
    #[tokio::test]
    async fn file_transfer_is_contained() {
        let dir = scratch_case("noite-sandbox-files");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let a = seed_app(&pool, "file-a").await;
        let b = seed_app(&pool, "file-b").await;
        for project in [&a, &b] {
            set_project_opt_in(&pool, project, true)
                .await
                .expect("opt in");
        }
        let now = "2026-12-04T00:00:00.000Z";
        let first = open(&mgr, &a, "file-a", open_req(), now, fake_checkout!(&[]))
            .await
            .expect("open first");
        let second = open(&mgr, &b, "file-b", open_req(), now, fake_checkout!(&[]))
            .await
            .expect("open second");
        for bad in ["../escape.txt", "/abs.txt", "", "a/../../b.txt"] {
            let err = write_file(&mgr, &a, &first.id, bad, b"x", now)
                .await
                .expect_err("traversal must refuse");
            assert!(matches!(err, SandboxError::Bad(_)), "path {:?}", bad);
        }
        write_file(&mgr, &a, &first.id, "nested/note.txt", b"from-a", now)
            .await
            .expect("write");
        write_file(&mgr, &b, &second.id, "nested/note.txt", b"from-b", now)
            .await
            .expect("write sibling");
        let body = read_file(&mgr, &a, &first.id, "nested/note.txt")
            .await
            .expect("read");
        assert_eq!(body, b"from-a");
        let body = read_file(&mgr, &b, &second.id, "nested/note.txt")
            .await
            .expect("read sibling");
        assert_eq!(body, b"from-b");
        let missing = read_file(&mgr, &a, &first.id, "nope.txt")
            .await
            .expect_err("missing");
        assert!(matches!(missing, SandboxError::NotFound));
        let big = vec![0u8; MAX_FILE_BYTES as usize + 1];
        let err = write_file(&mgr, &a, &first.id, "big.bin", &big, now)
            .await
            .expect_err("oversize");
        assert!(matches!(err, SandboxError::Bad(_)));
    }

    /// Exec runs with the fixed environment only: the marker vars are set
    /// and the runner's own secrets never cross over.
    #[tokio::test]
    async fn exec_env_is_fixed() {
        let dir = scratch_case("noite-sandbox-execenv");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "envenv-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let now = "2026-12-04T00:00:00.000Z";
        let view = open(
            &mgr,
            &project,
            "envenv-app",
            open_req(),
            now,
            fake_checkout!(&[]),
        )
        .await
        .expect("open");
        let scratch = mgr.scratch_path(&view.id);
        let env = exec_env(&scratch, &view.id);
        assert!(env.iter().any(|(k, v)| k == "NOITE_SANDBOX" && v == "1"));
        assert!(!env.iter().any(|(k, _)| k == "NOITE_MASTER_KEY"));
        assert!(!env.iter().any(|(k, _)| k == "AWS_SECRET_ACCESS_KEY"));
        assert!(!env.iter().any(|(k, _)| k == "RUNNER_TOKEN"));
        let started = start_exec(&mgr, &project, &view.id, "env", false, now)
            .await
            .expect("start env");
        let deadline = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let status = poll_exec(&mgr, &project, &started.exec_id)
                    .await
                    .expect("poll");
                if status.done {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("env finished");
        assert!(deadline.output.contains("NOITE_SANDBOX=1"));
        assert!(!deadline.output.contains("NOITE_MASTER_KEY="));
        assert_eq!(deadline.exit_code, Some(0));
    }

    /// Cancel kills the command but leaves the workspace live; close
    /// destroys the workspace. The two are never confused.
    #[tokio::test]
    async fn cancel_is_not_destroy() {
        let dir = scratch_case("noite-sandbox-cancel");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "cancel-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let now = "2026-12-04T00:00:00.000Z";
        let view = open(
            &mgr,
            &project,
            "cancel-app",
            open_req(),
            now,
            fake_checkout!(&[]),
        )
        .await
        .expect("open");
        let started = start_exec(&mgr, &project, &view.id, "sleep 60", false, now)
            .await
            .expect("start sleep");
        let cancelled = cancel_exec(&mgr, &project, &started.exec_id)
            .await
            .expect("cancel");
        assert!(cancelled.cancelled);
        let status = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let status = poll_exec(&mgr, &project, &started.exec_id)
                    .await
                    .expect("poll");
                if status.done {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancel settles");
        assert!(status.done);
        assert!(status.cancelled);
        // The workspace itself is untouched: it still runs commands.
        let row = get_in_project(&pool, &project, &view.id)
            .await
            .expect("lookup")
            .expect("row survives cancel");
        assert!(row.is_live());
        let again = start_exec(&mgr, &project, &view.id, "echo alive", false, now)
            .await
            .expect("exec after cancel");
        let done = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let status = poll_exec(&mgr, &project, &again.exec_id)
                    .await
                    .expect("poll");
                if status.done {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("echo finished");
        assert!(done.output.contains("alive"));
    }

    /// Cancel kills the whole process tree, not just the leader: `sh -c`
    /// forks the command, and an orphaned grandchild keeps the exec
    /// pipes open — the pumps never see EOF and the session never
    /// settles. The subshell touches its readiness file first, so the
    /// pipe-holding grandchild provably exists before the cancel lands;
    /// a leader-only kill wedges here for the full poll timeout.
    #[tokio::test]
    async fn cancel_kills_the_whole_process_tree() {
        let dir = scratch_case("noite-sandbox-canceltree");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "canceltree-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let now = "2026-12-04T00:00:00.000Z";
        let view = open(
            &mgr,
            &project,
            "canceltree-app",
            open_req(),
            now,
            fake_checkout!(&[]),
        )
        .await
        .expect("open");
        let started = start_exec(
            &mgr,
            &project,
            &view.id,
            "(touch .tree-ready; sleep 30) & wait",
            false,
            now,
        )
        .await
        .expect("start sleep tree");
        // The subshell forked before it touched the file, so the
        // pipe-holding grandchild exists before the cancel lands.
        let ready = mgr.scratch_path(&view.id).join(".tree-ready");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if ready.exists() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("subshell forked");
        let cancelled = cancel_exec(&mgr, &project, &started.exec_id)
            .await
            .expect("cancel");
        assert!(cancelled.cancelled);
        let status = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let status = poll_exec(&mgr, &project, &started.exec_id)
                    .await
                    .expect("poll");
                if status.done {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancel settles");
        assert!(status.done);
        assert!(status.cancelled);
    }

    /// PTY sessions stream output in chunks and are fenced to their
    /// project like plain execs.
    #[tokio::test]
    async fn pty_streams_and_is_fenced() {
        let dir = scratch_case("noite-sandbox-pty");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let a = seed_app(&pool, "pty-a").await;
        let b = seed_app(&pool, "pty-b").await;
        for project in [&a, &b] {
            set_project_opt_in(&pool, project, true)
                .await
                .expect("opt in");
        }
        let now = "2026-12-04T00:00:00.000Z";
        let view = open(&mgr, &a, "pty-a", open_req(), now, fake_checkout!(&[]))
            .await
            .expect("open");
        let started = start_exec(&mgr, &a, &view.id, "echo pty-out", true, now)
            .await
            .expect("start pty");
        assert!(started.pty);
        let done = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let status = poll_exec(&mgr, &a, &started.exec_id).await.expect("poll");
                if status.done {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pty finished");
        assert!(done.output.contains("pty-out"));
        let err = poll_exec(&mgr, &b, &started.exec_id)
            .await
            .expect_err("sibling pty");
        assert!(matches!(err, SandboxError::NotFound));
    }

    /// Port grants: mint shows the bearer once and lists only its digest
    /// prefix; re-grant rotates the stored digest; revocation stamps the
    /// row; the sweep revokes expired grants; close revokes everything on
    /// the sandbox.
    #[tokio::test]
    async fn ports_expire_revoke_and_die_with_the_sandbox() {
        let dir = scratch_case("noite-sandbox-ports");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "port-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let open_at = "2026-12-04T00:00:00.000Z";
        let mut req = open_req();
        req.ttl_seconds = Some(3600);
        let view = open(
            &mgr,
            &project,
            "port-app",
            req,
            open_at,
            fake_checkout!(&[]),
        )
        .await
        .expect("open");
        let grant = grant_port(&mgr, &project, &view.id, 3000, Some(600), open_at)
            .await
            .expect("grant");
        assert!(!grant.bearer.is_empty());
        let listed = list_ports(&mgr, &project, &view.id).await.expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].port, 3000);
        assert!(!listed[0].digest_prefix.is_empty());
        assert!(listed[0].revoked_at.is_none());
        assert_eq!(listed[0].expires_at, grant.expires_at);
        let prefix = listed[0].digest_prefix.clone();
        // Re-grant rotates: the stored digest changes, so the old bearer
        // no longer matches anything stored.
        let rotated = grant_port(
            &mgr,
            &project,
            &view.id,
            3000,
            Some(600),
            "2026-12-04T00:02:00.000Z",
        )
        .await
        .expect("re-grant");
        assert_ne!(rotated.bearer, grant.bearer);
        let listed = list_ports(&mgr, &project, &view.id).await.expect("list");
        assert_eq!(listed.len(), 1);
        assert_ne!(listed[0].digest_prefix, prefix);
        // Revocation stamps the row immediately.
        revoke_port(&mgr, &project, &view.id, 3000, "2026-12-04T00:04:00.000Z")
            .await
            .expect("revoke");
        let listed = list_ports(&mgr, &project, &view.id).await.expect("list");
        assert!(listed[0].revoked_at.is_some());
        // Expiry is reaped by the sweep without any dashboard call.
        grant_port(
            &mgr,
            &project,
            &view.id,
            4000,
            Some(60),
            "2026-12-04T00:05:00.000Z",
        )
        .await
        .expect("grant again");
        let report = sweep_once(&mgr, "2026-12-04T00:07:00.000Z")
            .await
            .expect("sweep");
        assert!(report.ports_revoked >= 1);
        let listed = list_ports(&mgr, &project, &view.id)
            .await
            .expect("list after sweep");
        assert!(
            listed
                .iter()
                .find(|entry| entry.port == 4000)
                .expect("grant row")
                .revoked_at
                .is_some(),
            "an expired grant is revoked by the sweep"
        );
        // A fresh grant dies with the sandbox: termination revokes it.
        grant_port(
            &mgr,
            &project,
            &view.id,
            5000,
            Some(600),
            "2026-12-04T00:07:30.000Z",
        )
        .await
        .expect("grant before close");
        close(
            &mgr,
            &project,
            &view.id,
            "operator",
            "2026-12-04T00:08:00.000Z",
        )
        .await
        .expect("close");
        let listed = list_ports(&mgr, &project, &view.id)
            .await
            .expect("list after close");
        assert!(
            listed.iter().all(|entry| entry.revoked_at.is_some()),
            "termination revokes every grant on the sandbox"
        );
    }

    /// Pure reclamation order: the absolute ceiling beats the requested
    /// TTL, which beats idleness; a broken clock keeps rows.
    #[tokio::test]
    async fn reclaim_decision_order() {
        let row = SandboxRow {
            id: "s".to_string(),
            project_id: "p".to_string(),
            sha: "aa".to_string(),
            image: "img".to_string(),
            status: "active".to_string(),
            generation: 1,
            requested_ttl_s: 3600,
            expires_at: "2026-12-04T01:00:00.000Z".to_string(),
            last_activity_at: "2026-12-04T00:00:00.000Z".to_string(),
            created_at: "2026-12-04T00:00:00.000Z".to_string(),
            updated_at: "2026-12-04T00:00:00.000Z".to_string(),
            closed_at: None,
            close_reason: None,
        };
        assert_eq!(
            decide_reclaim(&row, 1800, 604_800, "2026-12-04T00:10:00.000Z"),
            None
        );
        assert_eq!(
            decide_reclaim(&row, 300, 604_800, "2026-12-04T00:10:00.000Z"),
            Some(Reclaim::Idle)
        );
        assert_eq!(
            decide_reclaim(&row, 1800, 604_800, "2026-12-04T02:00:00.000Z"),
            Some(Reclaim::Ttl)
        );
        assert_eq!(
            decide_reclaim(&row, 1800, 3600, "2026-12-04T02:00:00.000Z"),
            Some(Reclaim::MaxLifetime)
        );
        assert_eq!(decide_reclaim(&row, 1800, 604_800, "not-a-time"), None);
    }

    /// The sweep reclaims idle and TTL rows end to end — scratch gone,
    /// ports revoked, quotas freed — without any dashboard involvement.
    #[tokio::test]
    async fn sweep_reclaims_without_the_dashboard() {
        let dir = scratch_case("noite-sandbox-sweep");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "sweep-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let open_at = "2026-12-04T00:00:00.000Z";
        let mut short = open_req();
        short.ttl_seconds = Some(3600);
        let first = open(
            &mgr,
            &project,
            "sweep-app",
            short,
            open_at,
            fake_checkout!(&[]),
        )
        .await
        .expect("open first");
        let second = open(
            &mgr,
            &project,
            "sweep-app",
            open_req(),
            open_at,
            fake_checkout!(&[]),
        )
        .await
        .expect("open second");
        // Recent port activity keeps the first live while the second idles
        // out; the assertions below pin the exact reclamation path.
        grant_port(
            &mgr,
            &project,
            &first.id,
            3000,
            Some(1800),
            "2026-12-04T00:30:00.000Z",
        )
        .await
        .expect("grant");
        assert!(mgr.scratch_path(&first.id).exists());
        // Idle reclaims the second (31 min without activity); the first was
        // active a minute ago.
        let report = sweep_once(&mgr, "2026-12-04T00:31:00.000Z")
            .await
            .expect("sweep");
        assert_eq!(report.closing, 1);
        assert_eq!(report.closed, 1);
        let second_row = get_row(&pool, &second.id)
            .await
            .expect("lookup")
            .expect("row");
        assert_eq!(second_row.status, "closed");
        assert!(!mgr.scratch_path(&second.id).exists());
        let first_row = get_row(&pool, &first.id)
            .await
            .expect("lookup")
            .expect("row");
        assert!(first_row.is_live());
        // TTL expiry then closes the first and revokes its port.
        let report = sweep_once(&mgr, "2026-12-04T01:01:00.000Z")
            .await
            .expect("sweep ttl");
        assert_eq!(report.expired, 1);
        assert_eq!(report.closed, 1);
        let first_row = get_row(&pool, &first.id)
            .await
            .expect("lookup")
            .expect("row");
        assert_eq!(first_row.status, "closed");
        assert_eq!(first_row.close_reason.as_deref(), Some("ttl"));
        assert!(!mgr.scratch_path(&first.id).exists());
        let listed = list_ports(&mgr, &project, &first.id)
            .await
            .expect("list after ttl sweep");
        assert!(
            listed
                .iter()
                .find(|entry| entry.port == 3000)
                .expect("grant row")
                .revoked_at
                .is_some(),
            "the ttl sweep revokes the sandbox's grants"
        );
        // Quotas are freed: the project opens again.
        open(
            &mgr,
            &project,
            "sweep-app",
            open_req(),
            "2026-12-04T01:02:00.000Z",
            fake_checkout!(&[]),
        )
        .await
        .expect("quota freed by reclamation");
    }

    /// Disabling the instance policy reclaims everything live on the next
    /// sweep; image last-use entries idle out through the pure selector.
    #[tokio::test]
    async fn policy_off_reclaims_and_images_gc() {
        let dir = scratch_case("noite-sandbox-policyoff");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "off-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let open_at = "2026-12-04T00:00:00.000Z";
        let view = open(
            &mgr,
            &project,
            "off-app",
            open_req(),
            open_at,
            fake_checkout!(&[]),
        )
        .await
        .expect("open");
        let mut off = crate::config::config_for_tests();
        off.work_dir = dir.path().to_string_lossy().into_owned();
        let off = SandboxManager::new(pool.clone(), Arc::new(off));
        let report = sweep_once(&off, "2026-12-04T00:01:00.000Z")
            .await
            .expect("sweep");
        assert_eq!(report.closing, 1);
        assert_eq!(report.closed, 1);
        let row = get_row(&pool, &view.id)
            .await
            .expect("lookup")
            .expect("row");
        assert_eq!(row.status, "closed");
        assert_eq!(row.close_reason.as_deref(), Some("policy_disabled"));
        let stale =
            select_stale_images(&[(POLICY_IMAGE, open_at)], 1800, "2026-12-04T01:00:00.000Z");
        assert_eq!(stale, vec![POLICY_IMAGE]);
        let fresh =
            select_stale_images(&[(POLICY_IMAGE, open_at)], 7200, "2026-12-04T01:00:00.000Z");
        assert!(fresh.is_empty());
        let broken = select_stale_images(&[(POLICY_IMAGE, open_at)], 10, "not-a-time");
        assert!(broken.is_empty());
    }

    /// Closing is terminal for operations: exec, files, and ports refuse
    /// on closing/closed rows, and double close conflicts.
    #[tokio::test]
    async fn terminal_rows_refuse_operations() {
        let dir = scratch_case("noite-sandbox-terminal");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "term-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let now = "2026-12-04T00:00:00.000Z";
        let view = open(
            &mgr,
            &project,
            "term-app",
            open_req(),
            now,
            fake_checkout!(&[]),
        )
        .await
        .expect("open");
        close(&mgr, &project, &view.id, "operator", now)
            .await
            .expect("close");
        let err = start_exec(&mgr, &project, &view.id, "echo hi", false, now)
            .await
            .expect_err("exec on closed");
        assert!(matches!(err, SandboxError::Conflict(_)));
        let err = write_file(&mgr, &project, &view.id, "x.txt", b"x", now)
            .await
            .expect_err("write on closed");
        assert!(matches!(err, SandboxError::Conflict(_)));
        let err = grant_port(&mgr, &project, &view.id, 3000, None, now)
            .await
            .expect_err("grant on closed");
        assert!(matches!(err, SandboxError::Conflict(_)));
        let err = close(&mgr, &project, &view.id, "operator", now)
            .await
            .expect_err("double close");
        assert!(matches!(err, SandboxError::Conflict(_)));
    }

    /// A checkout symlink out of the workspace redirects neither writes
    /// nor reads: the write is refused, the read never returns outside
    /// bytes, and the victim is untouched. Without descriptor-pinned
    /// opens, both operations would follow the link.
    #[tokio::test]
    #[cfg(unix)]
    async fn workspace_links_out_are_neither_followed_nor_read() {
        use std::os::unix::fs::symlink;
        let dir = scratch_case("noite-sandbox-links");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "links-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let now = "2026-12-04T00:00:00.000Z";
        let view = open(
            &mgr,
            &project,
            "links",
            open_req(),
            now,
            fake_checkout!(&[]),
        )
        .await
        .expect("open");
        let id = view.id;
        let repo = mgr.scratch_path(&id).join("repo");
        let guard_outside = crate::testutil::TempDir::new("noite-sandbox-victim");
        let outside = guard_outside.path().canonicalize().unwrap();
        std::fs::write(outside.join("secret"), "runner-only").unwrap();
        symlink(&outside, repo.join("redir")).unwrap();
        symlink(outside.join("secret"), repo.join("link.txt")).unwrap();
        // Write through a parent link: refused.
        let err = format!(
            "{:?}",
            write_file(&mgr, &project, &id, "repo/redir/evil.txt", b"x", now)
                .await
                .unwrap_err()
        );
        assert!(!outside.join("evil.txt").exists(), "{err}");
        // Write through a final link: refused, victim intact.
        let err = format!(
            "{:?}",
            write_file(&mgr, &project, &id, "repo/link.txt", b"pwned", now)
                .await
                .unwrap_err()
        );
        assert!(!err.contains("runner-only"), "{err}");
        assert_eq!(
            std::fs::read(outside.join("secret")).unwrap(),
            b"runner-only"
        );
        // Read through either link: never outside bytes.
        for rel in ["repo/redir/secret", "repo/link.txt"] {
            let out = read_file(&mgr, &project, &id, rel).await;
            assert!(
                out.is_err() || out.map(|b| b != b"runner-only".to_vec()).unwrap_or(true),
                "{rel} must not read outside bytes"
            );
        }
        // Plain files beside the links still work.
        write_file(&mgr, &project, &id, "repo/ok.txt", b"hi", now)
            .await
            .expect("plain write");
        assert_eq!(
            read_file(&mgr, &project, &id, "repo/ok.txt")
                .await
                .expect("plain read"),
            b"hi"
        );
    }

    /// A fifo in the workspace cannot hang a file read: the strict open
    /// refuses it without blocking. Guarded by an async deadline, so a
    /// regression fails by timeout instead of hanging the suite (the
    /// abandoned blocking-pool read is dropped with the timed-out future).
    #[tokio::test]
    #[cfg(unix)]
    async fn workspace_fifo_read_never_blocks() {
        let dir = scratch_case("noite-sandbox-fifo");
        let pool = test_pool().await;
        let mgr = test_mgr(pool.clone(), dir.path()).await;
        let project = seed_app(&pool, "fifo-app").await;
        set_project_opt_in(&pool, &project, true)
            .await
            .expect("opt in");
        let now = "2026-12-04T00:00:00.000Z";
        let view = open(&mgr, &project, "fifo", open_req(), now, fake_checkout!(&[]))
            .await
            .expect("open");
        let repo = mgr.scratch_path(&view.id).join("repo");
        let fifo = repo.join("stuck.txt");
        let raw = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_file(&mgr, &project, &view.id, "repo/stuck.txt"),
        )
        .await
        .expect("workspace read blocked past 10s");
        let err = format!("{out:?}");
        assert!(out.is_err(), "a fifo workspace file must fail, not parse");
        assert!(!err.contains("NotFound"), "{err}");
    }
}
