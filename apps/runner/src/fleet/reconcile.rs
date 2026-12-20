//! GitHub reconcile loop (stack spec §6.1): delivery hints → API-resolved tips →
//! unified targets.
//!
//! ```mermaid
//! stateDiagram-v2
//!   [*] --> Parked: no GitHub App config (owner step pending)
//!   Parked --> Draining: app configured, tick or wake
//!   Draining --> Draining: claim → resolve → advance → mark
//!   Draining --> Parked: config removed or sealed row fails
//! ```
//!
//! Trust rules (read-only first, never trust the wire):
//! - The webhook body is never authority. Deliveries persist only the
//!   immutable (`installation_id`, `repository_id`) hints; push SHAs are not
//!   stored and cannot be deployed.
//! - Tips come only from the GitHub API under a short-lived installation
//!   token minted for the bound installation. Fork PR heads live in another
//!   repository, so they never resolve to a tip here — and the loop only
//!   ever advances targets that already exist, never creating preview
//!   targets from webhook data. Untrusted refs therefore never execute.
//! - Operator authority holds inside the write: [`advance_desired`] refuses
//!   the pinned SHA (rollback/stop), and the generation fence refuses stale
//!   completions. Duplicate or reordered deliveries resolve the same current
//!   tip and converge (one `Advanced`, then `CoalescedSameSha`).
//! - Crash-safe: boot requeues claims orphaned between claim and mark, the
//!   pending set is durable so a dropped wake only delays work until the
//!   next 60 s poll, and failed batches release their claims for the next
//!   tick (reconciled rows are untouched by the requeue).
//! - Fail closed without App credentials: the loop parks with a
//!   blocking-sync error on every bound project and mints nothing — App
//!   setup (manifest, PEM, webhook secret) stays an explicit owner step.
//!
//! Parent integration contract:
//! - Boot applies [`ensure_schema`] next to `schema.sql`, then spawns
//!   [`run_forever`] with the webhook waker's receiver (see `main.rs`).
//! - [`sync_status`] / [`sync_status_all`] are the CLI/MCP/status read path
//!   for `last_observed_at`, `mirror_lag_s`, and blocking errors; mounting
//!   them on a route is parent-owned.
//! - Driving queued attempts past `Queued` (heavy-slot claim, build,
//!   migrate, activate, edge publish) belongs to the pipeline /
//!   SideProvisioner slice — this loop only advances `desired_sha`.
//! - REMAINDER (Setup): the customer-owned GitHub App provisioning
//!   (manifest handshake, PEM + webhook secret capture) writes through
//!   [`save_app`]; no stub setup runs here.
//! - PR triggers: `pull_request` open/synchronize/close events arrive via
//!   the webhook dispatch (`api::github_webhook` → `service::github_sync`),
//!   which advances the branch target to the API-resolved tip (never the
//!   body SHA), records/detaches the PR metadata, and refreshes the sticky
//!   comment. The loop still never creates targets from deliveries.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::{
    engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL},
    Engine as _,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::sync::watch;

use crate::api::github_webhook;
use crate::config::Config;
use crate::credentials::master_key::MasterKey;
use crate::deployment_target::{
    advance_desired, ensure_production_target, AdvanceOutcome, TargetIntent,
};

/// Reconcile cadence: polling converges duplicate, reordered, or missed
/// deliveries; the waker only shortens the wait.
pub const RECONCILE_INTERVAL_SECS: u64 = 60;

/// Batches drained per wake, bounding one tick's API + SQL work.
const MAX_BATCHES_PER_TICK: usize = 10;

/// Seal context for the GitHub App credentials blob.
const GITHUB_APP_CTX: &str = "github-app-v1";

/// AAD for the App blob: one App per install, so the identity is fixed.
const GITHUB_APP_AAD: &str = "github-app";

/// `instance_setting` row holding the sealed App blob.
const SETTING_GITHUB_APP: &str = "github.app_sealed";

/// `blocking_error` bound: GitHub error bodies echo API status text, so a
/// hostile or verbose reply must not bloat the status row.
const MAX_BLOCKING_ERROR_LEN: usize = 500;

/// DDL for the binding + sync-state tables, applied idempotently. The parent
/// boot applies it after `schema.sql` (bindings reference the `app` row).
pub static SCHEMA_RECONCILE: &str = include_str!("../../schema.reconcile.sql");

/// Apply [`SCHEMA_RECONCILE`] on a pool. Idempotent; safe to run on every
/// boot next to `schema.sql`.
pub async fn ensure_schema(pool: &SqlitePool) -> sqlx::Result<()> {
    sqlx::raw_sql(SCHEMA_RECONCILE).execute(pool).await?;
    Ok(())
}

/// The customer-owned GitHub App this install reconciles through (stack spec
/// §6.1): numeric App id, PEM bytes, webhook secret bytes. Opened per tick
/// from the sealed row — never logged, never in an API response or error.
#[derive(Clone, PartialEq, Eq)]
pub struct GithubApp {
    pub app_id: i64,
    pub pem: Vec<u8>,
    pub webhook_secret: Vec<u8>,
}

impl std::fmt::Debug for GithubApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubApp")
            .field("app_id", &self.app_id)
            .field("pem", &"[redacted]")
            .field("webhook_secret", &"[redacted]")
            .finish()
    }
}

/// Sealed blob shape in `instance_setting`: base64 nonce + ciphertext over
/// JSON `{app_id, pem_b64, secret_b64}`.
#[derive(Serialize, Deserialize)]
struct StoredApp {
    nonce_b64: String,
    ct_b64: String,
}

#[derive(Serialize, Deserialize)]
struct AppBlob {
    app_id: i64,
    pem_b64: String,
    secret_b64: String,
}

/// Read the sealed App config. `None` when the owner setup has not run yet
/// (the loop parks); an error when a stored row no longer opens under the
/// loaded key (KEK mismatch — fail closed, never fabricate or skip).
pub async fn load_app(pool: &SqlitePool, master: &MasterKey) -> anyhow::Result<Option<GithubApp>> {
    let Some(row) = crate::db::get_setting(pool, SETTING_GITHUB_APP).await? else {
        return Ok(None);
    };
    let stored: StoredApp = serde_json::from_str(&row).map_err(|_| {
        anyhow::anyhow!("github app sealed row is not valid; re-run the owner setup flow")
    })?;
    let nonce: [u8; 12] = B64
        .decode(stored.nonce_b64.as_bytes())
        .map_err(|_| {
            anyhow::anyhow!("github app sealed row is not valid; re-run the owner setup flow")
        })?
        .try_into()
        .map_err(|_| {
            anyhow::anyhow!("github app sealed row is not valid; re-run the owner setup flow")
        })?;
    let ct = B64.decode(stored.ct_b64.as_bytes()).map_err(|_| {
        anyhow::anyhow!("github app sealed row is not valid; re-run the owner setup flow")
    })?;
    let sealed = crate::credentials::master_key::Sealed {
        nonce,
        ciphertext: ct,
    };
    let pt = crate::credentials::master_key::open(master, GITHUB_APP_CTX, GITHUB_APP_AAD, &sealed)
        .map_err(|e| {
            anyhow::anyhow!("github app credentials do not open under the loaded master key: {e}")
        })?;
    let blob: AppBlob = serde_json::from_slice(&pt).map_err(|_| {
        anyhow::anyhow!("github app sealed row is not valid; re-run the owner setup flow")
    })?;
    let pem = B64.decode(blob.pem_b64.as_bytes()).map_err(|_| {
        anyhow::anyhow!("github app sealed row is not valid; re-run the owner setup flow")
    })?;
    let webhook_secret = B64.decode(blob.secret_b64.as_bytes()).map_err(|_| {
        anyhow::anyhow!("github app sealed row is not valid; re-run the owner setup flow")
    })?;
    if pem.is_empty() {
        anyhow::bail!("github app sealed row is not valid; re-run the owner setup flow");
    }
    Ok(Some(GithubApp {
        app_id: blob.app_id,
        pem,
        webhook_secret,
    }))
}

/// Write the sealed App config.
///
/// REMAINDER (Setup): written by the owner-provisioned GitHub App setup flow
/// (manifest handshake), which owns the verses and lives outside this loop.
/// Present so the storage contract is reviewable before that flow lands; no
/// caller seals App credentials yet.
#[cfg(test)]
pub async fn save_app(
    pool: &SqlitePool,
    master: &MasterKey,
    app_id: i64,
    pem: &[u8],
    webhook_secret: &[u8],
) -> anyhow::Result<()> {
    if pem.is_empty() {
        anyhow::bail!("github app private key must not be empty");
    }
    let blob = AppBlob {
        app_id,
        pem_b64: B64.encode(pem),
        secret_b64: B64.encode(webhook_secret),
    };
    let json = serde_json::to_vec(&blob)?;
    let sealed =
        crate::credentials::master_key::seal(master, GITHUB_APP_CTX, GITHUB_APP_AAD, &json)
            .map_err(|e| anyhow::anyhow!("github app seal failed: {e}"))?;
    let stored = StoredApp {
        nonce_b64: B64.encode(sealed.nonce),
        ct_b64: B64.encode(&sealed.ciphertext),
    };
    crate::db::set_setting(pool, SETTING_GITHUB_APP, &serde_json::to_string(&stored)?).await?;
    Ok(())
}

/// One project's reconcile binding: the installation + repository the loop
/// may advance it from. Delivery hints locate this row; nothing else trusts
/// them.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ProjectBinding {
    pub app_id: String,
    pub installation_id: i64,
    pub repository_id: i64,
}

/// Bind a project to its GitHub installation + repository.
///
/// REMAINDER (Setup): written by `project attach-github` (owner step), which
/// also owns the production-ref/branch mapping verses. Read by the loop;
/// nothing else writes bindings.
// REMAINDER (Setup): written by the `project attach-github` owner flow.
#[cfg(test)]
pub async fn bind_project(
    pool: &SqlitePool,
    app_id: &str,
    installation_id: i64,
    repository_id: i64,
) -> sqlx::Result<()> {
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query(
        "INSERT INTO github_project_binding (app_id, installation_id, repository_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET installation_id = excluded.installation_id, \
         repository_id = excluded.repository_id, updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(installation_id)
    .bind(repository_id)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Read one project's binding by its GitHub coordinates: the webhook PR
/// dispatch locates the project from delivery hints through this.
pub async fn binding_for_repo(
    pool: &SqlitePool,
    installation_id: i64,
    repository_id: i64,
) -> sqlx::Result<Option<ProjectBinding>> {
    sqlx::query_as(
        "SELECT app_id, installation_id, repository_id FROM github_project_binding \
         WHERE installation_id = ? AND repository_id = ?",
    )
    .bind(installation_id)
    .bind(repository_id)
    .fetch_optional(pool)
    .await
}

async fn bound_app_ids(pool: &SqlitePool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT app_id FROM github_project_binding ORDER BY app_id ASC")
        .fetch_all(pool)
        .await
}

/// One project's reconcile status: the read path for stack spec §6.1's
/// `last_observed_at` / `mirror_lag` / blocking-error exposure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSyncStatus {
    pub app_id: String,
    pub last_observed_at: Option<String>,
    pub last_tip_sha: Option<String>,
    pub mirror_lag_s: i64,
    pub blocking_error: Option<String>,
    pub pending_deliveries: i64,
}

/// One `github_sync_state` row: the persisted observation half of
/// [`ProjectSyncStatus`] (the pending count is read live).
type SyncStateRow = (Option<String>, Option<String>, i64, Option<String>);
/// Read one project's reconcile status: the persisted observation plus a
/// live count of deliveries still owed reconciliation for its binding.
pub async fn sync_status(pool: &SqlitePool, app_id: &str) -> sqlx::Result<ProjectSyncStatus> {
    let row: Option<SyncStateRow> = sqlx::query_as(
        "SELECT last_observed_at, last_tip_sha, mirror_lag_s, blocking_error \
         FROM github_sync_state WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    let (last_observed_at, last_tip_sha, mirror_lag_s, blocking_error) =
        row.unwrap_or((None, None, 0, None));
    let pending_deliveries = pending_for_app(pool, app_id).await?;
    Ok(ProjectSyncStatus {
        app_id: app_id.to_string(),
        last_observed_at,
        last_tip_sha,
        mirror_lag_s,
        blocking_error,
        pending_deliveries,
    })
}

/// Read every bound project's status, binding order.
pub async fn sync_status_all(pool: &SqlitePool) -> sqlx::Result<Vec<ProjectSyncStatus>> {
    let mut out = Vec::new();
    for app_id in bound_app_ids(pool).await? {
        out.push(sync_status(pool, &app_id).await?);
    }
    Ok(out)
}

async fn binding_ids(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Option<(i64, i64)>> {
    sqlx::query_as(
        "SELECT installation_id, repository_id FROM github_project_binding WHERE app_id = ?",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await
}

async fn pending_for_app(pool: &SqlitePool, app_id: &str) -> sqlx::Result<i64> {
    let Some((installation_id, repository_id)) = binding_ids(pool, app_id).await? else {
        return Ok(0);
    };
    let (n,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM github_delivery \
         WHERE reconciled_at IS NULL AND installation_id = ? AND repository_id = ?",
    )
    .bind(installation_id)
    .bind(repository_id)
    .fetch_one(pool)
    .await?;
    Ok(n)
}

async fn oldest_pending_at(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Option<String>> {
    let Some((installation_id, repository_id)) = binding_ids(pool, app_id).await? else {
        return Ok(None);
    };
    sqlx::query_scalar(
        "SELECT MIN(received_at) FROM github_delivery \
         WHERE reconciled_at IS NULL AND installation_id = ? AND repository_id = ?",
    )
    .bind(installation_id)
    .bind(repository_id)
    .fetch_one(pool)
    .await
}

async fn record_observation(
    pool: &SqlitePool,
    app_id: &str,
    tip: Option<&str>,
    now: &DateTime<Utc>,
) -> sqlx::Result<()> {
    let now = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query(
        "INSERT INTO github_sync_state (app_id, last_observed_at, last_tip_sha, mirror_lag_s, blocking_error, updated_at) \
         VALUES (?, ?, ?, 0, NULL, ?) \
         ON CONFLICT(app_id) DO UPDATE SET last_observed_at = excluded.last_observed_at, \
         last_tip_sha = excluded.last_tip_sha, mirror_lag_s = 0, blocking_error = NULL, \
         updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(&now)
    .bind(tip)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

fn truncate_blocking(raw: &str) -> String {
    if raw.len() <= MAX_BLOCKING_ERROR_LEN {
        return raw.to_string();
    }
    let mut end = MAX_BLOCKING_ERROR_LEN;
    while !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_string()
}

async fn record_blocking(
    pool: &SqlitePool,
    app_id: &str,
    error: &str,
    lag_s: i64,
    now: &DateTime<Utc>,
) -> sqlx::Result<()> {
    let now = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let short = truncate_blocking(error);
    sqlx::query(
        "INSERT INTO github_sync_state (app_id, last_observed_at, last_tip_sha, mirror_lag_s, blocking_error, updated_at) \
         VALUES (?, NULL, NULL, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET mirror_lag_s = excluded.mirror_lag_s, \
         blocking_error = excluded.blocking_error, updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(lag_s)
    .bind(&short)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Seconds between `now` and the oldest unreconciled delivery: 0 when
/// nothing waits. Takes the clock as a parameter so tests inject it.
fn lag_s(now: &DateTime<Utc>, oldest_received_at: Option<&str>) -> i64 {
    let Some(raw) = oldest_received_at else {
        return 0;
    };
    let Ok(ts) = DateTime::parse_from_rfc3339(raw) else {
        return 0;
    };
    (now.timestamp() - ts.timestamp()).max(0)
}

/// The current branch tips of one bound repository, resolved through the
/// API — the loop's only deployable truth.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoTips {
    pub default_branch: String,
    pub tips: BTreeMap<String, String>,
}

/// Read-only-first tip resolution: the loop observes through this, then
/// writes via [`advance_desired`]. Test fakes return canned tips;
/// production uses [`GithubApi`].
#[async_trait]
pub trait TipResolver: Send + Sync {
    async fn resolve(&self, installation_id: i64, repository_id: i64) -> anyhow::Result<RepoTips>;
}

/// A full commit SHA as GitHub reports it: 40 lowercase hex. Anything else
/// never reaches `advance_desired`.
fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Production [`TipResolver`]: current tips over HTTPS under a short-lived
/// installation token. Tokens live only in this call chain — minted per
/// resolve, never persisted, never logged.
pub struct GithubApi {
    client: reqwest::Client,
    api_base: String,
    app_id: i64,
    pem: Vec<u8>,
}

impl GithubApi {
    pub fn new(api_base: &str, app_id: i64, pem: Vec<u8>) -> anyhow::Result<Self> {
        Self::with_timeout(api_base, app_id, pem, Duration::from_secs(20))
    }

    /// Client with an explicit request timeout: the check-run reporter uses
    /// a shorter hop so a stuck GitHub API call never lingers in the
    /// background past the build it reports on.
    pub fn with_timeout(
        api_base: &str,
        app_id: i64,
        pem: Vec<u8>,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent("noite-runner reconcile (spec-v2-6.1)")
            .timeout(timeout)
            .build()?;
        Ok(Self {
            client,
            api_base: api_base.trim_end_matches('/').to_string(),
            app_id,
            pem,
        })
    }

    /// Mint a short-lived installation token and resolve the bound
    /// repository's `owner/name`, the two steps every repository-scoped
    /// write shares.
    async fn token_and_repo(
        &self,
        installation_id: i64,
        repository_id: i64,
    ) -> anyhow::Result<(String, String)> {
        let jwt = app_jwt(self.app_id, &self.pem)?;
        let token = installation_token(&self.client, &self.api_base, &jwt, installation_id).await?;
        let repo: RepoResponse = check_response(
            api_get(
                &self.client,
                &format!("{}/repositories/{repository_id}", self.api_base),
                &token,
            )
            .await?,
            "repository lookup",
        )
        .await?
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("github repository lookup decoded nothing usable: {e:#}"))?;
        Ok((token, repo.full_name))
    }

    async fn resolve_inner(
        &self,
        installation_id: i64,
        repository_id: i64,
    ) -> anyhow::Result<RepoTips> {
        let jwt = app_jwt(self.app_id, &self.pem)?;
        let token = installation_token(&self.client, &self.api_base, &jwt, installation_id).await?;
        let repo: RepoResponse = check_response(
            api_get(
                &self.client,
                &format!("{}/repositories/{repository_id}", self.api_base),
                &token,
            )
            .await?,
            "repository lookup",
        )
        .await?
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("github repository lookup decoded nothing usable: {e:#}"))?;
        let refs: Vec<RefResponse> = check_response(
            api_get(
                &self.client,
                &format!(
                    "{}/repos/{}/git/matching-refs/heads/",
                    self.api_base, repo.full_name
                ),
                &token,
            )
            .await?,
            "branch tip listing",
        )
        .await?
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("github branch tip listing decoded nothing usable: {e:#}"))?;
        let mut tips = BTreeMap::new();
        for r in refs {
            let Some(branch) = r.ref_.strip_prefix("refs/heads/") else {
                continue;
            };
            if branch.is_empty() || !valid_sha(&r.object.sha) {
                tracing::warn!(git_ref = %r.ref_, "github returned an unusable tip; skipping");
                continue;
            }
            tips.insert(branch.to_string(), r.object.sha);
        }
        Ok(RepoTips {
            default_branch: repo.default_branch,
            tips,
        })
    }

    /// Post (or patch) the sticky PR comment. Resolves the repository by
    /// id, lists the PR's issue comments for [`STICKY_MARKER`], and patches
    /// the match — creating the comment when absent, so re-runs converge
    /// on one comment. Returns the comment id when GitHub names one.
    pub async fn post_pr_comment(
        &self,
        installation_id: i64,
        repository_id: i64,
        pr_number: i64,
        body: &str,
    ) -> anyhow::Result<PostedComment> {
        let jwt = app_jwt(self.app_id, &self.pem)?;
        let token = installation_token(&self.client, &self.api_base, &jwt, installation_id).await?;
        let repo: RepoResponse = check_response(
            api_get(
                &self.client,
                &format!("{}/repositories/{repository_id}", self.api_base),
                &token,
            )
            .await?,
            "repository lookup",
        )
        .await?
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("github repository lookup decoded nothing usable: {e:#}"))?;
        let comments: Vec<serde_json::Value> = check_response(
            api_get(
                &self.client,
                &format!(
                    "{}/repos/{}/issues/{pr_number}/comments",
                    self.api_base, repo.full_name
                ),
                &token,
            )
            .await?,
            "issue comment listing",
        )
        .await?
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("github comment listing decoded nothing usable: {e:#}"))?;
        let payload = serde_json::json!({ "body": body });
        if let Some(existing_id) = find_sticky_comment_id(&comments) {
            let patched: PrComment = check_response(
                self.client
                    .patch(format!(
                        "{}/repos/{}/issues/comments/{}",
                        self.api_base, repo.full_name, existing_id
                    ))
                    .bearer_auth(&token)
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-30")
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|e| anyhow::anyhow!("github comment patch failed: {e:#}"))?,
                "sticky comment patch",
            )
            .await?
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("github comment patch decoded nothing usable: {e:#}"))?;
            return Ok(PostedComment {
                comment_id: Some(patched.id),
                updated: true,
            });
        }
        let created: PrComment = check_response(
            self.client
                .post(format!(
                    "{}/repos/{}/issues/{pr_number}/comments",
                    self.api_base, repo.full_name
                ))
                .bearer_auth(&token)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-30")
                .json(&payload)
                .send()
                .await
                .map_err(|e| anyhow::anyhow!("github comment post failed: {e:#}"))?,
            "sticky comment post",
        )
        .await?
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("github comment post decoded nothing usable: {e:#}"))?;
        Ok(PostedComment {
            comment_id: Some(created.id),
            updated: false,
        })
    }

    /// Mirror one workflow run's check results to the commit that triggered
    /// it (stack spec §8.1, v2.1): one status per job, all pinned to `sha`
    /// (the PR head the run observed, never the moving branch tip). The
    /// repository resolves by id, like the sticky comment above; contexts
    /// come from `workflows::status` (`noite/<check>`). Best-effort from the
    /// CI worker: a failed POST warns and never fails the run it reports on.
    pub async fn post_commit_statuses(
        &self,
        installation_id: i64,
        repository_id: i64,
        sha: &str,
        statuses: &[crate::workflows::status::CommitStatus],
    ) -> anyhow::Result<()> {
        let jwt = app_jwt(self.app_id, &self.pem)?;
        let token = installation_token(&self.client, &self.api_base, &jwt, installation_id).await?;
        let repo: RepoResponse = check_response(
            api_get(
                &self.client,
                &format!("{}/repositories/{repository_id}", self.api_base),
                &token,
            )
            .await?,
            "repository lookup",
        )
        .await?
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("github repository lookup decoded nothing usable: {e:#}"))?;
        for status in statuses {
            crate::workflows::status::post_commit_status(
                &self.client,
                &self.api_base,
                &token,
                &repo.full_name,
                sha,
                status,
            )
            .await?;
        }
        Ok(())
    }

    /// Create one GitHub check run (POST `/repos/{repo}/check-runs`) and
    /// return its id. The caller owns the payload and the best-effort
    /// policy; this method only fails closed on transport, token and API
    /// errors.
    pub async fn create_check_run(
        &self,
        installation_id: i64,
        repository_id: i64,
        body: &serde_json::Value,
    ) -> anyhow::Result<String> {
        let (token, full_name) = self.token_and_repo(installation_id, repository_id).await?;
        let resp = self
            .client
            .post(format!("{}/repos/{full_name}/check-runs", self.api_base))
            .bearer_auth(&token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("github check-run create request failed: {e:#}"))?;
        let parsed: serde_json::Value = check_response(resp, "check-run create")
            .await?
            .json()
            .await
            .map_err(|e| {
                anyhow::anyhow!("github check-run create decoded nothing usable: {e:#}")
            })?;
        match parsed.get("id") {
            Some(serde_json::Value::Number(n)) if !n.to_string().is_empty() => Ok(n.to_string()),
            Some(serde_json::Value::String(s)) if !s.is_empty() => Ok(s.clone()),
            _ => anyhow::bail!("github check-run create returned no id"),
        }
    }

    /// Complete a check run (PATCH `/repos/{repo}/check-runs/{id}`). The
    /// payload carries `status: completed`, the conclusion and the output;
    /// the caller owns the best-effort policy.
    pub async fn complete_check_run(
        &self,
        installation_id: i64,
        repository_id: i64,
        check_run_id: &str,
        body: &serde_json::Value,
    ) -> anyhow::Result<()> {
        if check_run_id.is_empty()
            || check_run_id
                .bytes()
                .any(|b| !(b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        {
            anyhow::bail!("github check-run id is not a safe identifier");
        }
        let (token, full_name) = self.token_and_repo(installation_id, repository_id).await?;
        let resp = self
            .client
            .patch(format!(
                "{}/repos/{full_name}/check-runs/{check_run_id}",
                self.api_base
            ))
            .bearer_auth(&token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("github check-run complete request failed: {e:#}"))?;
        check_response(resp, "check-run complete").await?;
        Ok(())
    }
}

#[async_trait]
impl TipResolver for GithubApi {
    async fn resolve(&self, installation_id: i64, repository_id: i64) -> anyhow::Result<RepoTips> {
        self.resolve_inner(installation_id, repository_id).await
    }
}

#[derive(Deserialize)]
struct RepoResponse {
    default_branch: String,
    full_name: String,
}

/// One GitHub issue comment as the patch/post endpoints return it: only
/// the id is ever read (the listing itself is scanned as raw JSON by
/// [`find_sticky_comment_id`]).
#[derive(Deserialize)]
struct PrComment {
    id: i64,
}

#[derive(Deserialize)]
struct RefResponse {
    #[serde(rename = "ref")]
    ref_: String,
    object: RefObject,
}

async fn api_get(
    client: &reqwest::Client,
    url: &str,
    token: &str,
) -> anyhow::Result<reqwest::Response> {
    client
        .get(url)
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("github api request failed: {e:#}"))
}

/// Fail closed on a non-2xx: the error carries the context and GitHub's
/// (truncated) message, never our credential.
async fn check_response(
    resp: reqwest::Response,
    context: &str,
) -> anyhow::Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    anyhow::bail!(
        "github {context} failed with {status}: {}",
        truncate_blocking(&body)
    );
}

#[derive(Deserialize)]
struct RefObject {
    sha: String,
}

#[derive(Deserialize)]
struct InstallationTokenResponse {
    token: String,
}

async fn installation_token(
    client: &reqwest::Client,
    api_base: &str,
    jwt: &str,
    installation_id: i64,
) -> anyhow::Result<String> {
    let url = format!("{api_base}/app/installations/{installation_id}/access_tokens");
    let resp = client
        .post(&url)
        .bearer_auth(jwt)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("github installation token request failed: {e:#}"))?;
    let parsed: InstallationTokenResponse = check_response(resp, "installation token mint")
        .await?
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("github installation token decoded nothing usable: {e:#}"))?;
    if parsed.token.is_empty() {
        anyhow::bail!("github issued an empty installation token");
    }
    Ok(parsed.token)
}

/// Mint the App JWT (RS256, 10-minute expiry): the only credential that can
/// mint installation tokens. The PEM never leaves this function and errors
/// never echo key material.
fn app_jwt(app_id: i64, pem: &[u8]) -> anyhow::Result<String> {
    let (label, der) = parse_pem(pem)?;
    let pkcs8 = match label.as_str() {
        "PRIVATE KEY" => der,
        "RSA PRIVATE KEY" => wrap_pkcs1_in_pkcs8(&der),
        _ => anyhow::bail!("unsupported github app key shape: expected PKCS#8 or PKCS#1 PEM"),
    };
    let key = ring::signature::RsaKeyPair::from_pkcs8(&pkcs8)
        .map_err(|_| anyhow::anyhow!("github app private key rejected"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| anyhow::anyhow!("clock error: {e:#}"))?
        .as_secs() as i64;
    let header = B64URL.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = B64URL.encode(format!(
        r#"{{"iat":{},"exp":{},"iss":"{}"}}"#,
        now - 60,
        now + 600,
        app_id
    ));
    let message = format!("{header}.{claims}");
    let mut sig = vec![0u8; key.public().modulus_len()];
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        message.as_bytes(),
        &mut sig,
    )
    .map_err(|_| anyhow::anyhow!("github app jwt signing failed"))?;
    Ok(format!("{message}.{}", B64URL.encode(&sig)))
}

/// Split a PEM block into its label and DER bytes. Rejects non-UTF-8,
/// headerless, and empty inputs without echoing any of them.
fn parse_pem(pem: &[u8]) -> anyhow::Result<(String, Vec<u8>)> {
    let text =
        std::str::from_utf8(pem).map_err(|_| anyhow::anyhow!("github app key is not PEM"))?;
    let mut label: Option<String> = None;
    let mut body = String::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("-----BEGIN ") {
            label = rest.strip_suffix("-----").map(str::to_string);
        } else if line.starts_with("-----END ") {
            break;
        } else if label.is_some() && !line.is_empty() {
            body.push_str(line);
        }
    }
    let label = label
        .filter(|l| !l.is_empty())
        .ok_or_else(|| anyhow::anyhow!("github app key has no PEM header"))?;
    let der = B64
        .decode(body.as_bytes())
        .map_err(|_| anyhow::anyhow!("github app key body is not base64"))?;
    if der.is_empty() {
        anyhow::bail!("github app key body is empty");
    }
    Ok((label, der))
}

/// Wrap a PKCS#1 RSAPrivateKey in a PKCS#8 PrivateKeyInfo so one parser
/// covers both PEM shapes GitHub issues. Pure DER construction; the bytes
/// stay in memory only.
fn wrap_pkcs1_in_pkcs8(rsa_der: &[u8]) -> Vec<u8> {
    const RSA_OID: &[u8] = &[
        0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01,
    ];
    let mut inner = vec![0x02, 0x01, 0x00];
    inner.extend_from_slice(&[0x30, 0x0d]);
    inner.extend_from_slice(RSA_OID);
    inner.extend_from_slice(&[0x05, 0x00]);
    inner.push(0x04);
    inner.extend_from_slice(&der_len(rsa_der.len()));
    inner.extend_from_slice(rsa_der);
    let mut out = vec![0x30];
    out.extend_from_slice(&der_len(inner.len()));
    out.extend_from_slice(&inner);
    out
}

fn der_len(len: usize) -> Vec<u8> {
    if len < 128 {
        vec![len as u8]
    } else {
        let mut bytes = Vec::new();
        let mut n = len;
        while n > 0 {
            bytes.push((n & 0xff) as u8);
            n >>= 8;
        }
        bytes.reverse();
        let mut out = vec![0x80 | bytes.len() as u8];
        out.extend_from_slice(&bytes);
        out
    }
}

/// What one wake's drain did. Returned (not just logged) so tests assert the
/// outcome without reading process-global state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    /// True when the loop parked for missing App config (no claims taken).
    pub parked: bool,
    /// Claimed deliveries processed this wake.
    pub deliveries: usize,
    /// `advance_desired` calls that allocated a fresh generation.
    pub advanced: usize,
    /// Observations that coalesced onto an in-flight SHA.
    pub coalesced: usize,
    /// Observations refused by an operator pin (stop/rollback holds).
    pub pins_held: usize,
}

/// Production tick: open the App config, drain the pending set in batches,
/// resolve current tips, advance bound targets, mark reconciled.
pub async fn tick_once(
    pool: &SqlitePool,
    cfg: &Config,
    now: DateTime<Utc>,
) -> anyhow::Result<TickReport> {
    let master = cfg.require_master_key()?;
    let app = match load_app(pool, master).await {
        Ok(app) => app,
        Err(e) => {
            // A sealed row that does not open under the loaded key is a KEK
            // mismatch: refuse loudly (never fabricate or skip) and park the
            // bound projects with the same message.
            let msg = format!("github app credentials do not open: {e:#}");
            park_all(pool, &msg, now).await?;
            return Err(anyhow::anyhow!("{msg}"));
        }
    };
    let Some(app) = app else {
        let msg =
            "github app is not configured (owner step: `noite github setup`); reconcile parked"
                .to_string();
        park_all(pool, &msg, now).await?;
        return Ok(TickReport {
            parked: true,
            ..TickReport::default()
        });
    };
    let api = GithubApi::new(&cfg.github_api_base, app.app_id, app.pem)?;
    tick_with(pool, cfg, &api, now).await
}

/// Test seam: the same drain over an injected resolver (no network).
pub async fn tick_with(
    pool: &SqlitePool,
    cfg: &Config,
    resolver: &dyn TipResolver,
    now: DateTime<Utc>,
) -> anyhow::Result<TickReport> {
    let mut report = TickReport::default();
    for _ in 0..MAX_BATCHES_PER_TICK {
        let claimed = github_webhook::claim_pending(pool, github_webhook::CLAIM_BATCH).await?;
        if claimed.is_empty() {
            break;
        }
        report.deliveries += claimed.len();
        // A failed batch releases its claims for the next tick and stops
        // this one: reclaiming inside the same tick would spin on a sick
        // API until the batch cap instead of backing off to the cadence.
        if drain_batch(pool, cfg, resolver, &claimed, now, &mut report).await? {
            break;
        }
    }
    Ok(report)
}

async fn drain_batch(
    pool: &SqlitePool,
    cfg: &Config,
    resolver: &dyn TipResolver,
    claimed: &[String],
    now: DateTime<Utc>,
    report: &mut TickReport,
) -> anyhow::Result<bool> {
    let hints = github_webhook::delivery_hints(pool, claimed).await?;
    let mut groups: BTreeMap<(i64, i64), Vec<github_webhook::DeliveryHint>> = BTreeMap::new();
    let mut settled: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for hint in hints {
        match (hint.installation_id, hint.repository_id) {
            (Some(inst), Some(repo)) => groups.entry((inst, repo)).or_default().push(hint),
            // Hintless deliveries locate nothing and are never authority:
            // settle them rather than stacking the pending set.
            _ => settled.push(hint.delivery_id),
        }
    }
    for ((inst, repo), hints) in &groups {
        let ids: Vec<String> = hints.iter().map(|h| h.delivery_id.clone()).collect();
        let oldest = hints.first().map(|h| h.received_at.as_str());
        match binding_for_repo(pool, *inst, *repo).await? {
            None => {
                tracing::info!(
                    installation_id = inst,
                    repository_id = repo,
                    deliveries = ids.len(),
                    "no project bound to delivery hints; marking reconciled"
                );
                settled.extend(ids);
            }
            Some(binding) => match reconcile_project(pool, cfg, resolver, &binding, now).await {
                Ok(stats) => {
                    report.advanced += stats.advanced;
                    report.coalesced += stats.coalesced;
                    report.pins_held += stats.pins_held;
                    settled.extend(ids);
                }
                Err(e) => {
                    // Status first is wrong here: if the status write fails
                    // the claims must already be released, or the batch
                    // strands until the next boot. Release first, then
                    // record; a status-write failure still requeues.
                    let msg = format!("{e:#}");
                    match record_blocking(pool, &binding.app_id, &msg, lag_s(&now, oldest), &now)
                        .await
                    {
                        Ok(()) => failed.extend(ids),
                        Err(db_err) => {
                            tracing::warn!(
                                error = %format!("{db_err:#}"),
                                "github sync status write failed; requeuing the batch"
                            );
                            github_webhook::requeue_claims(pool).await?;
                            return Err(db_err.into());
                        }
                    }
                }
            },
        }
    }
    if !settled.is_empty() {
        github_webhook::mark_reconciled(pool, &settled).await?;
    }
    if !failed.is_empty() {
        // Crash-safe: claims held across a failed resolve are released so
        // the next tick reclaims them; rows already marked reconciled above
        // are untouched by the requeue.
        github_webhook::requeue_claims(pool).await?;
    }
    Ok(!failed.is_empty())
}

#[derive(Debug, Default)]
struct ProjectStats {
    advanced: usize,
    coalesced: usize,
    pins_held: usize,
}

async fn reconcile_project(
    pool: &SqlitePool,
    cfg: &Config,
    resolver: &dyn TipResolver,
    binding: &ProjectBinding,
    now: DateTime<Utc>,
) -> anyhow::Result<ProjectStats> {
    let tips = resolver
        .resolve(binding.installation_id, binding.repository_id)
        .await
        .map_err(|e| anyhow::anyhow!("tip resolve failed: {e:#}"))?;
    let mut stats = ProjectStats::default();
    // Production follows the default branch only — never a body SHA, never
    // a fork ref (fork heads live in another repository and never resolve).
    if let Some(sha) = tips.tips.get(&tips.default_branch) {
        let target = ensure_production_target(pool, &binding.app_id).await?;
        let outcome = advance_desired(pool, &target.id, sha, TargetIntent::Deploy).await?;
        if outcome.is_applied() {
            stats.advanced += 1;
        } else {
            match outcome {
                AdvanceOutcome::CoalescedSameSha { .. } => stats.coalesced += 1,
                AdvanceOutcome::Advanced { .. } => {}
                AdvanceOutcome::RefusedPinned { .. } => {
                    stats.pins_held += 1;
                    tracing::info!(app_id = %binding.app_id, sha = %sha, "production tip is operator-pinned; holding");
                }
                // Unreachable through the superseding entry point (only the
                // upload path refuses in-flight): hold the tick like a pin.
                AdvanceOutcome::RefusedInFlight { .. } => {
                    stats.pins_held += 1;
                    tracing::info!(app_id = %binding.app_id, sha = %sha, "production tip lost a busy target; holding");
                }
            }
        }
        record_observation(pool, &binding.app_id, Some(sha), &now).await?;
    } else {
        // Known repo, no deployable default tip (e.g. an empty repository):
        // nothing to advance, but the observation still converges the batch.
        tracing::info!(app_id = %binding.app_id, default_branch = %tips.default_branch, "no tip for the default branch; nothing to advance");
        record_observation(pool, &binding.app_id, None, &now).await?;
    }
    // Previews follow only branches that already have a target: the loop
    // never creates targets from webhook data, so an untrusted ref can never
    // gain one here.
    for target in preview_targets(pool, &binding.app_id).await? {
        let Some(branch) = target.source_ref.strip_prefix("refs/heads/") else {
            continue;
        };
        if branch.is_empty() {
            continue;
        }
        let Some(sha) = tips.tips.get(branch) else {
            continue;
        };
        let outcome = advance_desired(pool, &target.id, sha, TargetIntent::Deploy).await?;
        if outcome.is_applied() {
            stats.advanced += 1;
        } else {
            match outcome {
                AdvanceOutcome::CoalescedSameSha { .. } => stats.coalesced += 1,
                AdvanceOutcome::Advanced { .. } => {}
                AdvanceOutcome::RefusedPinned { .. } => {
                    stats.pins_held += 1;
                    tracing::info!(app_id = %binding.app_id, source_ref = %target.source_ref, "preview tip is operator-pinned; holding");
                }
                // Unreachable through the superseding entry point (only the
                // upload path refuses in-flight): hold the tick like a pin.
                AdvanceOutcome::RefusedInFlight { .. } => {
                    stats.pins_held += 1;
                    tracing::info!(app_id = %binding.app_id, source_ref = %target.source_ref, "preview tip lost a busy target; holding");
                }
            }
        }
    }
    // Reconnect divergence report: the tick just resolved live tips, so if
    // an outage was in effect, name the local-only commits the remote
    // dropped. Observability only — a failed report warns, never fails
    // the batch that just recovered.
    if let Err(e) = report_reconnect(pool, cfg, binding, &tips.tips).await {
        tracing::warn!(app_id = %binding.app_id, error = %e, "reconnect report failed; continuing");
    }
    Ok(stats)
}
/// Reconnect pass entry: slug lookup plus the mirror divergence report.
/// Best effort — a missing project or an unreadable mirror skips quietly;
/// errors come back for the caller to log, never to fail the batch.
async fn report_reconnect(
    pool: &SqlitePool,
    cfg: &Config,
    binding: &ProjectBinding,
    remote: &std::collections::BTreeMap<String, String>,
) -> anyhow::Result<()> {
    let Some(app_row) = crate::db::get_app(pool, &binding.app_id)
        .await
        .map_err(|e| anyhow::anyhow!("project read failed: {e:#}"))?
    else {
        return Ok(());
    };
    crate::git::mirror::reconnect_pass(pool, cfg, &binding.app_id, &app_row.slug, remote)
        .await
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("{e}"))
}

#[derive(sqlx::FromRow)]
struct PreviewTarget {
    id: String,
    source_ref: String,
}

async fn preview_targets(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Vec<PreviewTarget>> {
    sqlx::query_as(
        "SELECT id, source_ref FROM deployment_target \
         WHERE app_id = ? AND kind = 'preview' ORDER BY source_ref ASC",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await
}

// PR triggers and the sticky status comment (stack spec §6.1).
//
// A pull request attaches to its branch's preview target — it never
// allocates a second environment. `ensure_branch_target` creates that
// target on PR open/synchronize (explicit event-driven entry, never from
// webhook data alone: callers advance only to the API-resolved tip), and
// `detach_pr_on_close` drops the PR metadata while keeping the target row
// (an explicitly configured or pinned branch preview survives its PR).
//
// Posting the sticky comment (and attach-github provisioning) needs the
// customer-owned App credentials. Without them every PR path returns
// `PrCommentOutcome::Parked` with the owner step as its pointer — the
// reconcile loop already parks the same way, so nothing here fabricates
// work while setup is pending.
//
// The PR-metadata table lives in `schema.reconcile.sql` next to
// `SCHEMA_RECONCILE` (single DDL source; boot applies it once, the entry
// points below re-apply it idempotently through `ensure_schema`).

/// The `(installation_id, repository_id)` binding for one project, when the
/// project is attached to a GitHub repository.
pub async fn binding_for_app(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Option<(i64, i64)>> {
    binding_ids(pool, app_id).await
}

/// The canonical preview ref for a branch, or `None` when the branch name
/// can never be a ref. Branches may nest (`feat/x`); they may not escape,
/// blank out, or spell the production ref.
pub fn branch_source_ref(branch: &str) -> Option<String> {
    if branch.is_empty()
        || branch == "production"
        || branch
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        || branch.starts_with(['/', '-', '.'])
        || branch.ends_with('/')
        || branch.contains("..")
        || branch.contains("//")
    {
        return None;
    }
    Some(format!("refs/heads/{branch}"))
}

/// Get-or-create the preview target for a branch (PR open/synchronize
/// entry). Refuses an unusable branch name loudly instead of creating a
/// target no ref can ever resolve to.
pub async fn ensure_branch_target(
    pool: &SqlitePool,
    app_id: &str,
    branch: &str,
) -> anyhow::Result<crate::deployment_target::DeploymentTarget> {
    use crate::deployment_target::ensure_preview_target;
    let Some(source_ref) = branch_source_ref(branch) else {
        anyhow::bail!("refusing unusable branch name {branch:?}");
    };
    crate::deployment_target::store::apply_schema(pool)
        .await
        .map_err(|e| anyhow::anyhow!("targets schema unavailable: {e:#}"))?;
    ensure_schema(pool)
        .await
        .map_err(|e| anyhow::anyhow!("pr schema unavailable: {e:#}"))?;
    ensure_preview_target(pool, app_id, &source_ref)
        .await
        .map_err(|e| anyhow::anyhow!("preview target for branch {branch:?} unavailable: {e:#}"))
}

/// Record a PR open/synchronize on a branch: which PR, at what head. The
/// `head_sha` is the API-resolved tip (never the webhook body's claim).
pub async fn record_pr_open(
    pool: &SqlitePool,
    app_id: &str,
    branch: &str,
    pr_number: i64,
    head_sha: &str,
) -> sqlx::Result<()> {
    ensure_schema(pool).await?;
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query(
        "INSERT INTO github_pr (app_id, branch, pr_number, head_sha, updated_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(app_id, branch) DO UPDATE SET pr_number = excluded.pr_number, \
         head_sha = excluded.head_sha, updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(branch)
    .bind(pr_number)
    .bind(head_sha)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Detach PR metadata on PR close. Deletes only the metadata row: a pinned
/// or explicitly configured branch target (and its serving route) survives
/// its PR. Returns whether a row was attached.
pub async fn detach_pr_on_close(
    pool: &SqlitePool,
    app_id: &str,
    branch: &str,
) -> sqlx::Result<bool> {
    ensure_schema(pool).await?;
    let done = sqlx::query("DELETE FROM github_pr WHERE app_id = ? AND branch = ?")
        .bind(app_id)
        .bind(branch)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Read one branch's attached PR metadata, if any.
pub async fn pr_for_branch(
    pool: &SqlitePool,
    app_id: &str,
    branch: &str,
) -> sqlx::Result<Option<PrMeta>> {
    ensure_schema(pool).await?;
    sqlx::query_as(
        "SELECT app_id, branch, pr_number, head_sha, comment_id FROM github_pr \
         WHERE app_id = ? AND branch = ?",
    )
    .bind(app_id)
    .bind(branch)
    .fetch_optional(pool)
    .await
}

/// One attached-PR row: the metadata [`detach_pr_on_close`] removes.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct PrMeta {
    pub app_id: String,
    pub branch: String,
    pub pr_number: i64,
    pub head_sha: Option<String>,
    pub comment_id: Option<i64>,
}

/// The owner step a parked PR path waits on. The loop already parks without
/// App credentials; these pointers name the exact pending work so a parked
/// comment or attach is visible instead of silently skipped.
pub fn parked_pointer(action: &str) -> String {
    format!(
        "github app is not configured (owner step: `noite github setup`); {action} parked until then"
    )
}

/// Marker naming the one sticky comment per PR. The poster updates the
/// comment carrying it and creates it when absent, so re-deliveries and
/// re-runs converge on one comment.
pub const STICKY_MARKER: &str = "<!-- noite-farol-status -->";

/// Replay state as the sticky comment reports it: matched/diff/errored plus
/// the revocable link to the redacted diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaySummary {
    pub state: String,
    pub url: String,
}

/// The sticky PR comment body (stack spec §6.1): preview URL, exact serving
/// SHA, D1 migration status, and the Replay summary with its link. Pure so
/// tests pin the shape without the network.
pub fn sticky_comment_body(
    preview_url: &str,
    serving_sha: Option<&str>,
    d1_status: &str,
    replay: Option<&ReplaySummary>,
) -> String {
    let serving = serving_sha.unwrap_or("not yet serving");
    let replay_line = match replay {
        Some(summary) => format!("Replay: {} ({})", summary.state, summary.url),
        None => "Replay: not run for this SHA".to_string(),
    };
    format!(
        "{STICKY_MARKER}\n**Noite preview** — {preview_url}\n- Serving: `{serving}`\n- D1: {d1_status}\n- {replay_line}\n"
    )
}

/// Scan listed issue comments for the sticky one. Pure: the poster updates
/// the match and creates the comment when nothing matches.
pub fn find_sticky_comment_id(comments: &[serde_json::Value]) -> Option<i64> {
    comments.iter().find_map(|comment| {
        let body = comment.get("body")?.as_str()?;
        body.contains(STICKY_MARKER)
            .then(|| comment.get("id")?.as_i64())?
    })
}

/// What one sticky-comment sync did. `Parked` carries the owner step the
/// install waits on — posting and attach provisioning stay parked (never
/// fabricated) while App credentials are absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrCommentOutcome {
    Posted { comment_id: i64, updated: bool },
    Parked { pointer: String },
}

/// Refresh the sticky comment for a branch's PR: preview URL, serving SHA,
/// D1 status. Idempotent via [`STICKY_MARKER`]: re-runs update the one
/// comment instead of multiplying them. Parked (never fabricated) without
/// App credentials or without an attached repository.
pub async fn sync_pr_comment(
    pool: &SqlitePool,
    cfg: &Config,
    master: &MasterKey,
    app_id: &str,
    branch: &str,
    pr_number: i64,
) -> anyhow::Result<PrCommentOutcome> {
    let Some(app) = load_app(pool, master)
        .await
        .map_err(|e| anyhow::anyhow!("github app credentials do not open: {e:#}"))?
    else {
        return Ok(PrCommentOutcome::Parked {
            pointer: parked_pointer("sticky PR comment + attach-github provisioning"),
        });
    };
    let Some((installation_id, repository_id)) = binding_ids(pool, app_id).await? else {
        return Ok(PrCommentOutcome::Parked {
            pointer: "project is not attached to a GitHub repository \
                 (owner step: attach-github provisioning); sticky PR comment parked until then"
                .to_string(),
        });
    };
    let Some(source_ref) = branch_source_ref(branch) else {
        anyhow::bail!("refusing unusable branch name {branch:?}");
    };
    // The comment reports the committed preview state, never a
    // deployment-local guess: serving SHA comes from the target row.
    let target: Option<crate::deployment_target::DeploymentTarget> = sqlx::query_as(
        "SELECT id, app_id, kind, source_ref, desired_sha, current_generation, \
         serving_sha, serving_deployment_id, pinned_sha, pinned_reason, created_at, updated_at \
         FROM deployment_target WHERE app_id = ? AND source_ref = ?",
    )
    .bind(app_id)
    .bind(&source_ref)
    .fetch_optional(pool)
    .await
    .map_err(|e| anyhow::anyhow!("preview target read failed: {e:#}"))?;
    let Some(target) = target else {
        return Ok(PrCommentOutcome::Parked {
            pointer: format!(
                "no preview target for branch {branch:?} yet; sticky PR comment parked until it exists"
            ),
        });
    };
    let app_row = crate::db::get_app(pool, app_id)
        .await
        .map_err(|e| anyhow::anyhow!("project read failed: {e:#}"))?;
    let Some(app_row) = app_row else {
        anyhow::bail!("project {app_id} is gone");
    };
    let host = crate::edge::preview_auth::flat_preview_hostname(
        &app_row.slug,
        app_id,
        &source_ref,
        &cfg.base_domain,
    );
    let d1_status = match target.serving_sha.as_deref() {
        Some(_) => "migrations applied",
        None => "not yet migrated",
    };
    let body = sticky_comment_body(
        &format!("https://{host}"),
        target.serving_sha.as_deref(),
        d1_status,
        None,
    );
    let api = GithubApi::new(&cfg.github_api_base, app.app_id, app.pem)?;
    let posted = api
        .post_pr_comment(installation_id, repository_id, pr_number, &body)
        .await?;
    if let Some(comment_id) = posted.comment_id {
        sqlx::query("UPDATE github_pr SET comment_id = ? WHERE app_id = ? AND branch = ?")
            .bind(comment_id)
            .bind(app_id)
            .bind(branch)
            .execute(pool)
            .await
            .map_err(|e| anyhow::anyhow!("comment id store failed: {e:#}"))?;
    }
    Ok(PrCommentOutcome::Posted {
        comment_id: posted.comment_id.unwrap_or(0),
        updated: posted.updated,
    })
}

/// One posted (or patched) sticky comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedComment {
    pub comment_id: Option<i64>,
    pub updated: bool,
}

/// Preview auto-seed discovery (stack spec §6.1): the repo-level synthetic seed
/// applied on preview creation after migrations, so reviewers never land on
/// an empty database. `configured` is the project's `seed_sql` path when
/// set, resolved under the source root like every other repo-relative
/// path; otherwise `noite.seed.sql` at the root. Returns the file only when
/// it exists, is a regular file, and stays under the root — anything else
/// is `None` (no seed, no failure: previews without a seed file simply
/// deploy empty).
pub fn preview_seed_sql(src_dir: &Path, configured: Option<&str>) -> Option<PathBuf> {
    let root = src_dir.canonicalize().ok()?;
    let rel = configured.unwrap_or("noite.seed.sql");
    if rel.is_empty() {
        return None;
    }
    let joined = root.join(rel);
    // `symlink_metadata` follows nothing: a symlinked seed reports as one
    // here even when its target is a regular file.
    let meta = std::fs::symlink_metadata(&joined).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let canonical = joined.canonicalize().ok()?;
    if !canonical.starts_with(&root) {
        return None;
    }
    Some(canonical)
}

/// What one PR open/synchronize did. `Parked` carries the owner step the
/// install waits on; a refused pin names the held tip so the operator —
/// not the loop — decides the next move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrTriggerOutcome {
    Advanced {
        generation: i64,
        deployment_id: String,
    },
    Coalesced {
        generation: i64,
    },
    RefusedPinned {
        pinned_sha: Option<String>,
    },
    Parked {
        pointer: String,
    },
}

/// Advance a branch preview target on PR open/synchronize. The wire SHA is
/// never authority: the branch tip comes only from the API resolver, and
/// the target advances only to that tip. PR metadata records the PR (so PR
/// close can detach it); the comment refresh stays an explicit follow-up
/// ([`sync_pr_comment`]) so a comment outage never fails the trigger.
pub async fn pr_opened_with(
    pool: &SqlitePool,
    resolver: &dyn TipResolver,
    installation_id: i64,
    repository_id: i64,
    app_id: &str,
    branch: &str,
    pr_number: i64,
) -> anyhow::Result<PrTriggerOutcome> {
    let tips = resolver
        .resolve(installation_id, repository_id)
        .await
        .map_err(|e| anyhow::anyhow!("tip resolve failed: {e:#}"))?;
    let Some(tip) = tips.tips.get(branch) else {
        anyhow::bail!("branch {branch:?} has no API-resolved tip; refusing the trigger");
    };
    if !valid_sha(tip) {
        anyhow::bail!(
            "github resolved an unusable tip for branch {branch:?}; refusing the trigger"
        );
    }
    let target = ensure_branch_target(pool, app_id, branch).await?;
    let outcome = advance_desired(pool, &target.id, tip, TargetIntent::Deploy)
        .await
        .map_err(|e| anyhow::anyhow!("desired advance failed: {e:#}"))?;
    // Record the PR on every non-refused path: the metadata is what PR
    // close detaches, and a coalesced re-delivery still names its PR.
    match &outcome {
        AdvanceOutcome::Advanced { .. } | AdvanceOutcome::CoalescedSameSha { .. } => {
            record_pr_open(pool, app_id, branch, pr_number, tip)
                .await
                .map_err(|e| anyhow::anyhow!("pr metadata record failed: {e:#}"))?;
        }
        AdvanceOutcome::RefusedPinned { .. } => {}
        // Unreachable through the superseding entry point (only the upload
        // path refuses in-flight): no PR metadata to record.
        AdvanceOutcome::RefusedInFlight { .. } => {}
    }
    Ok(match outcome {
        AdvanceOutcome::Advanced {
            generation,
            deployment_id,
        } => PrTriggerOutcome::Advanced {
            generation,
            deployment_id,
        },
        AdvanceOutcome::CoalescedSameSha { generation } => {
            PrTriggerOutcome::Coalesced { generation }
        }
        AdvanceOutcome::RefusedPinned { pinned_sha } => {
            tracing::info!(app_id = %app_id, branch = %branch, "PR trigger hit the operator pin; holding");
            PrTriggerOutcome::RefusedPinned { pinned_sha }
        }
        // Unreachable through the superseding entry point: fail loudly
        // rather than fabricate a trigger outcome for a busy target.
        AdvanceOutcome::RefusedInFlight { .. } => {
            anyhow::bail!("PR trigger lost a busy target; retry the tick")
        }
    })
}

/// Park every bound project with one blocking-sync error. Runs when the App
/// config is absent (or does not open): claims are never taken, so nothing
/// needs requeueing — the pending set waits for setup.
async fn park_all(pool: &SqlitePool, reason: &str, now: DateTime<Utc>) -> sqlx::Result<()> {
    for app_id in bound_app_ids(pool).await? {
        let oldest = oldest_pending_at(pool, &app_id).await?;
        record_blocking(pool, &app_id, reason, lag_s(&now, oldest.as_deref()), &now).await?;
    }
    Ok(())
}

/// The reconciler's forever loop: crash recovery, an immediate drain, then
/// the 60 s tick plus the webhook waker drain. Never panics out: a failed
/// tick logs and retries on the next wake.
pub async fn run_forever(
    pool: SqlitePool,
    config: Config,
    mut waker_rx: watch::Receiver<u64>,
    shutdown: Arc<AtomicBool>,
) {
    let Ok(()) = ensure_schema(&pool).await.map_err(|e| {
        tracing::error!(error = %format!("{e:#}"), "github reconcile schema failed; loop parked");
        e
    }) else {
        return;
    };
    match github_webhook::requeue_claims(&pool).await {
        Ok(n) if n > 0 => {
            tracing::info!(requeued = n, "github reconcile reclaimed orphaned claims")
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "github reconcile requeue failed; next boot retries")
        }
    }
    // Drain before serving: converge anything accepted before the crash.
    tick_and_log(&pool, &config).await;
    let mut interval = tokio::time::interval(Duration::from_secs(RECONCILE_INTERVAL_SECS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = interval.tick() => {},
            changed = waker_rx.changed() => {
                if changed.is_err() {
                    // The router dropped its waker: teardown is in flight.
                    break;
                }
            }
        }
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        tick_and_log(&pool, &config).await;
    }
}

async fn tick_and_log(pool: &SqlitePool, config: &Config) {
    match tick_once(pool, config, Utc::now()).await {
        Ok(report) => {
            if report.deliveries > 0 || report.parked {
                let pending = github_webhook::pending_count(pool).await.unwrap_or(-1);
                tracing::info!(
                    parked = report.parked,
                    deliveries = report.deliveries,
                    advanced = report.advanced,
                    coalesced = report.coalesced,
                    pins_held = report.pins_held,
                    pending,
                    "github reconcile tick"
                );
                // Per-project exposure of the same `sync_status` surface the
                // CLI/MCP read path serves: a parked or failing loop names
                // every blocked project here, not just in the status rows.
                match sync_status_all(pool).await {
                    Ok(statuses) => {
                        for status in statuses {
                            if let Some(error) = status.blocking_error.as_deref() {
                                tracing::warn!(
                                    app_id = %status.app_id,
                                    mirror_lag_s = status.mirror_lag_s,
                                    pending = status.pending_deliveries,
                                    error = %error,
                                    "github reconcile blocked for project"
                                );
                            } else if report.deliveries > 0 {
                                tracing::debug!(
                                    app_id = %status.app_id,
                                    last_tip_sha = ?status.last_tip_sha,
                                    mirror_lag_s = status.mirror_lag_s,
                                    "github reconcile project status"
                                );
                            }
                        }
                    }
                    Err(e) => tracing::warn!(
                        error = %format!("{e:#}"),
                        "github reconcile status read failed"
                    ),
                }
            } else {
                tracing::debug!("github reconcile tick: idle");
            }
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "github reconcile tick failed; next tick retries")
        }
    }
}

/// Test-only RSA fixture shared with sibling modules (the check-run reporter
/// tests sign the same App JWT path). Never a real credential.
#[cfg(test)]
pub(crate) fn test_app_pem() -> Vec<u8> {
    tests::TEST_PKCS1_PEM.as_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::master_key;
    use crate::deployment_target::{ensure_preview_target, get_target, record_pin, PinReason};

    const APP_ID: &str = "app-1";
    const INST: i64 = 10;
    const REPO: i64 = 20;
    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SHA_F: &str = "ffffffffffffffffffffffffffffffffffffffff";

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-04T12:00:00Z")
            .expect("fixed test time")
            .to_utc()
    }

    async fn memory_db() -> SqlitePool {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        for schema in [
            include_str!("../../schema.sql"),
            include_str!("../../schema.targets.sql"),
            github_webhook::DELIVERY_SCHEMA,
            SCHEMA_RECONCILE,
        ] {
            sqlx::query(schema)
                .execute(&pool)
                .await
                .expect("test schema");
        }
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app-1', 'shop', 'seed', 'shop.localhost', 'git/shop/', 's3://noite/fleets/shop', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .expect("seed app row");
        pool
    }

    async fn bind(pool: &SqlitePool) {
        bind_project(pool, APP_ID, INST, REPO)
            .await
            .expect("bind project");
    }

    async fn deliver(pool: &SqlitePool, id: &str) -> bool {
        github_webhook::record_delivery(pool, id, "push", Some(INST), Some(REPO))
            .await
            .expect("record delivery")
    }

    /// Canned tips (or a failure) for one installation + repository.
    #[derive(Default)]
    struct FakeResolver {
        tips: BTreeMap<(i64, i64), RepoTips>,
        fail: Vec<(i64, i64)>,
    }

    impl FakeResolver {
        fn with_tips(inst: i64, repo: i64, default: &str, tips: &[(&str, &str)]) -> Self {
            let mut map = BTreeMap::new();
            map.insert(
                (inst, repo),
                RepoTips {
                    default_branch: default.to_string(),
                    tips: tips
                        .iter()
                        .map(|(b, s)| (b.to_string(), s.to_string()))
                        .collect(),
                },
            );
            Self {
                tips: map,
                fail: Vec::new(),
            }
        }

        fn failing(inst: i64, repo: i64) -> Self {
            Self {
                tips: BTreeMap::new(),
                fail: vec![(inst, repo)],
            }
        }
    }

    #[async_trait]
    impl TipResolver for FakeResolver {
        async fn resolve(
            &self,
            installation_id: i64,
            repository_id: i64,
        ) -> anyhow::Result<RepoTips> {
            if self.fail.contains(&(installation_id, repository_id)) {
                anyhow::bail!("fake api down");
            }
            Ok(self
                .tips
                .get(&(installation_id, repository_id))
                .cloned()
                .unwrap_or_default())
        }
    }

    async fn production_target_id(pool: &SqlitePool) -> String {
        ensure_production_target(pool, APP_ID)
            .await
            .expect("production target")
            .id
    }

    async fn desired_of(pool: &SqlitePool, target_id: &str) -> (Option<String>, i64) {
        let t = get_target(pool, target_id)
            .await
            .expect("read target")
            .expect("target exists");
        (t.desired_sha, t.current_generation)
    }

    /// Duplicate deliveries collapse (same id dedups) and reordered branches
    /// converge: one advance, then coalescing onto the in-flight SHA.
    #[tokio::test]
    async fn duplicate_and_reordered_deliveries_converge() {
        let pool = memory_db().await;
        bind(&pool).await;
        assert!(deliver(&pool, "d-1").await);
        assert!(!deliver(&pool, "d-1").await, "same delivery id dedups");
        assert!(deliver(&pool, "d-2").await);
        let tips = FakeResolver::with_tips(INST, REPO, "main", &[("main", SHA_B)]);
        let report = tick_with(
            &pool,
            &crate::config::config_for_tests(),
            &tips,
            fixed_now(),
        )
        .await
        .expect("drain");
        assert_eq!(report.deliveries, 2);
        assert_eq!(report.advanced, 1);
        let target_id = production_target_id(&pool).await;
        let (desired, generation) = desired_of(&pool, &target_id).await;
        assert_eq!(desired.as_deref(), Some(SHA_B));
        // A redelivered event for the same tip coalesces: no new generation.
        assert!(deliver(&pool, "d-3").await);
        let report = tick_with(
            &pool,
            &crate::config::config_for_tests(),
            &tips,
            fixed_now(),
        )
        .await
        .expect("drain");
        assert_eq!((report.advanced, report.coalesced), (0, 1));
        assert_eq!(
            desired_of(&pool, &target_id).await,
            (Some(SHA_B.into()), generation)
        );
        assert_eq!(
            github_webhook::pending_count(&pool).await.expect("count"),
            0
        );
        pool.close().await;
    }

    /// Production follows the default branch only — never a body SHA, never
    /// another branch's tip. (Bodies are not even stored.)
    #[tokio::test]
    async fn production_follows_the_default_branch_only() {
        let pool = memory_db().await;
        bind(&pool).await;
        deliver(&pool, "d-1").await;
        let tips =
            FakeResolver::with_tips(INST, REPO, "main", &[("main", SHA_A), ("other", SHA_F)]);
        tick_with(
            &pool,
            &crate::config::config_for_tests(),
            &tips,
            fixed_now(),
        )
        .await
        .expect("drain");
        let target_id = production_target_id(&pool).await;
        assert_eq!(
            desired_of(&pool, &target_id).await.0.as_deref(),
            Some(SHA_A)
        );
        pool.close().await;
    }

    /// Previews advance only for branches with an existing target; unknown
    /// branches (and fork refs, which never resolve) gain no target.
    #[tokio::test]
    async fn previews_advance_only_existing_targets() {
        let pool = memory_db().await;
        bind(&pool).await;
        let preview = ensure_preview_target(&pool, APP_ID, "refs/heads/feat")
            .await
            .expect("preview target");
        deliver(&pool, "d-1").await;
        let tips = FakeResolver::with_tips(
            INST,
            REPO,
            "main",
            &[("main", SHA_A), ("feat", SHA_F), ("evil", SHA_B)],
        );
        let report = tick_with(
            &pool,
            &crate::config::config_for_tests(),
            &tips,
            fixed_now(),
        )
        .await
        .expect("drain");
        assert_eq!(report.advanced, 2, "production plus the one bound preview");
        let (desired, _) = desired_of(&pool, &preview.id).await;
        assert_eq!(desired.as_deref(), Some(SHA_F));
        let (rows,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM deployment_target")
            .fetch_one(&pool)
            .await
            .expect("count targets");
        assert_eq!(rows, 2, "no target is ever created from webhook data");
        pool.close().await;
    }

    /// A delivery whose hints match no binding settles without touching any
    /// target — a fork repository can never resolve to one.
    #[tokio::test]
    async fn unbound_delivery_settles_without_targets() {
        let pool = memory_db().await;
        bind(&pool).await;
        github_webhook::record_delivery(&pool, "d-fork", "push", Some(99), Some(98))
            .await
            .expect("fork delivery");
        let tips = FakeResolver::with_tips(INST, REPO, "main", &[("main", SHA_A)]);
        let report = tick_with(
            &pool,
            &crate::config::config_for_tests(),
            &tips,
            fixed_now(),
        )
        .await
        .expect("drain");
        assert_eq!((report.deliveries, report.advanced), (1, 0));
        let (rows,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM deployment_target")
            .fetch_one(&pool)
            .await
            .expect("count targets");
        assert_eq!(rows, 0);
        assert_eq!(
            github_webhook::pending_count(&pool).await.expect("count"),
            0
        );
        pool.close().await;
    }

    /// An operator stop/rollback pin holds: the pinned tip is refused, the
    /// generation does not move, and the loop reports it instead of erroring.
    #[tokio::test]
    async fn operator_pin_holds_the_rejected_tip() {
        let pool = memory_db().await;
        bind(&pool).await;
        deliver(&pool, "d-1").await;
        let tips = FakeResolver::with_tips(INST, REPO, "main", &[("main", SHA_A)]);
        tick_with(
            &pool,
            &crate::config::config_for_tests(),
            &tips,
            fixed_now(),
        )
        .await
        .expect("advance");
        let target_id = production_target_id(&pool).await;
        let (_, generation) = desired_of(&pool, &target_id).await;
        record_pin(&pool, &target_id, PinReason::Stop, SHA_A)
            .await
            .expect("pin");
        deliver(&pool, "d-2").await;
        let report = tick_with(
            &pool,
            &crate::config::config_for_tests(),
            &tips,
            fixed_now(),
        )
        .await
        .expect("drain");
        assert_eq!((report.pins_held, report.advanced), (1, 0));
        assert_eq!(
            desired_of(&pool, &target_id).await,
            (Some(SHA_A.into()), generation),
            "the pin holds the generation, not just the sha"
        );
        pool.close().await;
    }

    /// Without App credentials the loop parks before claiming: the pending
    /// set survives and every bound project carries the blocking error.
    #[tokio::test]
    async fn parks_without_app_config() {
        let pool = memory_db().await;
        bind(&pool).await;
        deliver(&pool, "d-1").await;
        let cfg = crate::config::config_for_tests();
        let report = tick_once(&pool, &cfg, fixed_now())
            .await
            .expect("park, not fail");
        assert!(report.parked);
        assert_eq!(report.deliveries, 0);
        assert_eq!(
            github_webhook::pending_count(&pool).await.expect("count"),
            1,
            "parked claims nothing"
        );
        let status = sync_status(&pool, APP_ID).await.expect("status");
        assert!(status.blocking_error.is_some(), "blocking error is exposed");
        assert_eq!(status.last_observed_at, None);
        assert_eq!(status.pending_deliveries, 1);
        pool.close().await;
    }

    /// Branch names map to one preview ref each; unusable names never
    /// become targets. Nested branches are fine, escapes are not.
    #[test]
    fn branch_names_map_to_single_preview_refs() {
        assert_eq!(
            branch_source_ref("feat"),
            Some("refs/heads/feat".to_string())
        );
        assert_eq!(
            branch_source_ref("feat/x"),
            Some("refs/heads/feat/x".to_string())
        );
        for bad in [
            "",
            "production",
            "-feat",
            "/feat",
            ".feat",
            "feat/",
            "fe at",
            "feat\nx",
            "../main",
            "feat//x",
        ] {
            assert_eq!(branch_source_ref(bad), None, "{bad:?} must not map");
        }
    }

    /// Async half of the branch-name test: an unusable name fails loudly
    /// instead of creating a target no ref can resolve to. (Split out so
    /// the table above stays a plain `#[test]`.)
    #[tokio::test]
    async fn unusable_branch_names_fail_loudly() {
        let pool = memory_db().await;
        assert!(ensure_branch_target(&pool, APP_ID, "../main")
            .await
            .is_err());
        assert!(ensure_branch_target(&pool, APP_ID, "").await.is_err());
        let (rows,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM deployment_target")
            .fetch_one(&pool)
            .await
            .expect("count");
        assert_eq!(rows, 0, "no target is ever created for a bad name");
        pool.close().await;
    }

    /// PR open records metadata on the branch target; PR close detaches
    /// only the metadata — a pinned branch target (and its route) survives
    /// its PR, so close can never delete an explicitly configured preview.
    #[tokio::test]
    async fn pr_close_detaches_metadata_but_keeps_the_target() {
        use crate::deployment_target::PinReason;
        let pool = memory_db().await;
        let target = ensure_branch_target(&pool, APP_ID, "feat")
            .await
            .expect("branch target");
        record_pr_open(&pool, APP_ID, "feat", 7, SHA_A)
            .await
            .expect("record open");
        let meta = pr_for_branch(&pool, APP_ID, "feat")
            .await
            .expect("read")
            .expect("attached");
        assert_eq!((meta.pr_number, meta.head_sha.as_deref()), (7, Some(SHA_A)));
        // Pin the branch target the way an operator stop/rollback does.
        crate::deployment_target::record_pin(&pool, &target.id, PinReason::Stop, SHA_A)
            .await
            .expect("pin");
        assert!(detach_pr_on_close(&pool, APP_ID, "feat")
            .await
            .expect("detach"));
        assert!(pr_for_branch(&pool, APP_ID, "feat")
            .await
            .expect("read")
            .is_none());
        assert!(!detach_pr_on_close(&pool, APP_ID, "feat")
            .await
            .expect("detach again"));
        let kept = crate::deployment_target::get_target(&pool, &target.id)
            .await
            .expect("read")
            .expect("the pinned target survives its PR");
        assert_eq!(kept.pinned_sha.as_deref(), Some(SHA_A));
        pool.close().await;
    }

    /// The sticky body names the preview URL, the exact serving SHA, the
    /// D1 status, and the Replay summary — one marker, one comment.
    #[test]
    fn sticky_body_reports_preview_serving_d1_and_replay() {
        let body = sticky_comment_body(
            "https://shop-p-abcdef12.example.com",
            Some(SHA_A),
            "migrations applied",
            Some(&ReplaySummary {
                state: "DiffFound".to_string(),
                url: "https://runner/api/v1/replays/r-1".to_string(),
            }),
        );
        assert!(body.starts_with(STICKY_MARKER));
        assert_eq!(body.matches(STICKY_MARKER).count(), 1);
        for needle in [
            "https://shop-p-abcdef12.example.com",
            SHA_A,
            "migrations applied",
            "DiffFound",
            "https://runner/api/v1/replays/r-1",
        ] {
            assert!(body.contains(needle), "body names {needle}");
        }
        let unserved = sticky_comment_body("https://x/", None, "not yet migrated", None);
        assert!(unserved.contains("not yet serving"));
        assert!(unserved.contains("not run for this SHA"));
        // The poster finds the marked comment and nothing else.
        let comments = vec![
            serde_json::json!({ "id": 1, "body": "looks good" }),
            serde_json::json!({ "id": 2, "body": format!("{STICKY_MARKER}\nold") }),
        ];
        assert_eq!(find_sticky_comment_id(&comments), Some(2));
        assert_eq!(find_sticky_comment_id(&comments[..1]), None);
    }

    /// Without App credentials the comment sync parks with the owner step
    /// as its pointer — never fabricated, never attempted.
    #[tokio::test]
    async fn sticky_comment_parks_without_app_config() {
        let pool = memory_db().await;
        let cfg = crate::config::config_for_tests();
        let master = master_key::test_key();
        match sync_pr_comment(&pool, &cfg, &master, APP_ID, "feat", 7)
            .await
            .expect("park, not fail")
        {
            PrCommentOutcome::Parked { pointer } => {
                assert!(pointer.contains("noite github setup"), "got {pointer}");
            }
            other => panic!("must park without App credentials, got {other:?}"),
        }
        pool.close().await;
    }

    /// Attached but App-less projects park the comment with the attach
    /// pointer: provisioning (not the loop) owns the next step.
    #[tokio::test]
    async fn sticky_comment_parks_without_a_binding() {
        let pool = memory_db().await;
        save_app(&pool, &master_key::test_key(), 42, b"pem", b"secret")
            .await
            .expect("owner setup");
        let cfg = crate::config::config_for_tests();
        let master = master_key::test_key();
        match sync_pr_comment(&pool, &cfg, &master, APP_ID, "feat", 7)
            .await
            .expect("park, not fail")
        {
            PrCommentOutcome::Parked { pointer } => {
                assert!(pointer.contains("attach-github"), "got {pointer}");
            }
            other => panic!("must park without a binding, got {other:?}"),
        }
        pool.close().await;
    }

    /// PR open advances the branch target to the API-resolved tip (never
    /// the wire's claim) and records the PR; a redelivery of the same tip
    /// coalesces onto the in-flight attempt.
    #[tokio::test]
    async fn pr_open_advances_to_the_api_tip_only() {
        let pool = memory_db().await;
        bind(&pool).await;
        let tips = FakeResolver::with_tips(INST, REPO, "main", &[("feat", SHA_F)]);
        let first = pr_opened_with(&pool, &tips, INST, REPO, APP_ID, "feat", 7)
            .await
            .expect("open");
        let generation = match first {
            PrTriggerOutcome::Advanced {
                generation,
                deployment_id,
            } => {
                assert!(!deployment_id.is_empty());
                generation
            }
            other => panic!("open must advance, got {other:?}"),
        };
        let target =
            crate::deployment_target::ensure_preview_target(&pool, APP_ID, "refs/heads/feat")
                .await
                .expect("branch target");
        assert_eq!(target.desired_sha.as_deref(), Some(SHA_F));
        assert_eq!(target.current_generation, generation);
        let meta = pr_for_branch(&pool, APP_ID, "feat")
            .await
            .expect("read")
            .expect("PR recorded");
        assert_eq!((meta.pr_number, meta.head_sha.as_deref()), (7, Some(SHA_F)));
        // Redelivery: same tip coalesces, metadata still names its PR.
        let second = pr_opened_with(&pool, &tips, INST, REPO, APP_ID, "feat", 7)
            .await
            .expect("redelivery");
        assert_eq!(second, PrTriggerOutcome::Coalesced { generation });
        pool.close().await;
    }

    /// A PR for a branch the API does not resolve fails loudly instead of
    /// advancing to a wire claim — and an operator pin holds the trigger.
    #[tokio::test]
    async fn pr_open_refuses_unknown_branches_and_holds_pins() {
        use crate::deployment_target::PinReason;
        let pool = memory_db().await;
        bind(&pool).await;
        let tips = FakeResolver::with_tips(INST, REPO, "main", &[("main", SHA_A)]);
        assert!(pr_opened_with(&pool, &tips, INST, REPO, APP_ID, "ghost", 9)
            .await
            .is_err());
        let target = ensure_branch_target(&pool, APP_ID, "feat")
            .await
            .expect("target");
        crate::deployment_target::record_pin(&pool, &target.id, PinReason::Stop, SHA_F)
            .await
            .expect("pin");
        let pinned = FakeResolver::with_tips(INST, REPO, "main", &[("feat", SHA_F)]);
        match pr_opened_with(&pool, &pinned, INST, REPO, APP_ID, "feat", 9)
            .await
            .expect("pin holds")
        {
            PrTriggerOutcome::RefusedPinned { pinned_sha } => {
                assert_eq!(pinned_sha.as_deref(), Some(SHA_F));
            }
            other => panic!("a pinned tip must hold, got {other:?}"),
        }
        pool.close().await;
    }

    /// Seed discovery: `noite.seed.sql` at the root, or the configured
    /// path under it. Missing, escaping, and symlinked seeds are no seed —
    /// previews without one simply deploy empty.
    #[test]
    fn preview_seed_discovery_stays_in_the_root() {
        let dir = crate::testutil::TempDir::new("noite-pr-seed");
        assert_eq!(preview_seed_sql(dir.path(), None), None);
        std::fs::write(
            dir.path().join("noite.seed.sql"),
            "INSERT INTO t VALUES (1);\n",
        )
        .expect("seed");
        let found = preview_seed_sql(dir.path(), None).expect("default seed");
        assert!(found.starts_with(dir.path().canonicalize().expect("root")));
        assert_eq!(
            preview_seed_sql(dir.path(), Some("noite.seed.sql")),
            preview_seed_sql(dir.path(), None)
        );
        assert_eq!(preview_seed_sql(dir.path(), Some("missing.sql")), None);
        assert_eq!(preview_seed_sql(dir.path(), Some("../escape.sql")), None);
        assert_eq!(preview_seed_sql(dir.path(), Some("")), None);
    }

    /// A sealed App row that does not open under the loaded key fails
    /// closed (never fabricated) and parks the bound projects.
    #[tokio::test]
    async fn mismatched_seal_fails_closed() {
        let pool = memory_db().await;
        bind(&pool).await;
        deliver(&pool, "d-1").await;
        save_app(&pool, &master_key::test_key(), 42, b"pem", b"secret")
            .await
            .expect("owner setup");
        let mut cfg = crate::config::config_for_tests();
        cfg.master_key = Some(MasterKey::generate());
        let err = tick_once(&pool, &cfg, fixed_now())
            .await
            .expect_err("KEK mismatch must fail");
        assert!(format!("{err:#}").contains("do not open"), "got {err:#}");
        let status = sync_status(&pool, APP_ID).await.expect("status");
        assert!(status.blocking_error.is_some());
        assert_eq!(
            github_webhook::pending_count(&pool).await.expect("count"),
            1
        );
        pool.close().await;
    }

    /// A crash between claim and mark strands `claimed = 1` rows; the boot
    /// requeue releases them and the next drain converges.
    #[tokio::test]
    async fn crash_between_claim_and_mark_recovers() {
        let pool = memory_db().await;
        bind(&pool).await;
        deliver(&pool, "d-1").await;
        let claimed = github_webhook::claim_pending(&pool, 8)
            .await
            .expect("claim");
        assert_eq!(claimed, vec!["d-1".to_string()]);
        // Crash: no mark. Boot requeues.
        assert_eq!(
            github_webhook::requeue_claims(&pool)
                .await
                .expect("requeue"),
            1
        );
        let tips = FakeResolver::with_tips(INST, REPO, "main", &[("main", SHA_B)]);
        let report = tick_with(
            &pool,
            &crate::config::config_for_tests(),
            &tips,
            fixed_now(),
        )
        .await
        .expect("drain");
        assert_eq!((report.deliveries, report.advanced), (1, 1));
        pool.close().await;
    }

    /// A failed resolve records the blocking error and mirror lag, releases
    /// the claims, and keeps the pending set; the next success clears it.
    #[tokio::test]
    async fn blocking_error_and_lag_are_exposed_then_cleared() {
        let pool = memory_db().await;
        bind(&pool).await;
        deliver(&pool, "d-1").await;
        sqlx::query("UPDATE github_delivery SET received_at = '2026-12-04T10:00:00Z'")
            .execute(&pool)
            .await
            .expect("pin received_at");
        let down = FakeResolver::failing(INST, REPO);
        let report = tick_with(
            &pool,
            &crate::config::config_for_tests(),
            &down,
            fixed_now(),
        )
        .await
        .expect("drain");
        assert_eq!(report.deliveries, 1);
        assert_eq!(report.advanced, 0);
        let status = sync_status(&pool, APP_ID).await.expect("status");
        assert!(status.blocking_error.is_some(), "blocking error is exposed");
        assert_eq!(status.mirror_lag_s, 7200);
        assert_eq!(status.last_observed_at, None);
        assert_eq!(
            github_webhook::pending_count(&pool).await.expect("count"),
            1,
            "failed claims are released, not lost"
        );
        let tips = FakeResolver::with_tips(INST, REPO, "main", &[("main", SHA_A)]);
        tick_with(
            &pool,
            &crate::config::config_for_tests(),
            &tips,
            fixed_now(),
        )
        .await
        .expect("recover");
        let status = sync_status(&pool, APP_ID).await.expect("status");
        assert_eq!(status.blocking_error, None, "success clears the block");
        assert_eq!(status.mirror_lag_s, 0);
        assert_eq!(status.last_tip_sha.as_deref(), Some(SHA_A));
        assert!(status.last_observed_at.is_some());
        pool.close().await;
    }

    /// The App seal round-trips; a wrong key or tampered row fails without
    /// leaking material.
    #[tokio::test]
    async fn app_seal_round_trips_and_fails_closed() {
        let pool = memory_db().await;
        let master = master_key::test_key();
        assert!(load_app(&pool, &master).await.expect("read").is_none());
        save_app(&pool, &master, 42, b"pem-bytes", b"secret-bytes")
            .await
            .expect("save");
        let app = load_app(&pool, &master)
            .await
            .expect("read")
            .expect("app stored");
        assert_eq!(app.app_id, 42);
        assert_eq!(app.pem, b"pem-bytes".to_vec());
        assert_eq!(app.webhook_secret, b"secret-bytes".to_vec());
        assert!(format!("{app:?}").contains("[redacted]"), "debug redacts");
        let other = MasterKey::generate();
        assert!(load_app(&pool, &other).await.is_err());
        sqlx::query(
            "UPDATE instance_setting SET value = 'not-json' WHERE key = 'github.app_sealed'",
        )
        .execute(&pool)
        .await
        .expect("tamper");
        let err = load_app(&pool, &master).await.expect_err("tamper fails");
        assert!(!format!("{err:#}").contains("not-json"));
        pool.close().await;
    }

    /// PKCS#1 wraps into a parseable PKCS#8; headerless and empty inputs fail.
    #[test]
    fn pkcs1_wraps_into_parseable_pkcs8() {
        let (label, der) = parse_pem(TEST_PKCS1_PEM.as_bytes()).expect("fixture parses");
        assert_eq!(label, "RSA PRIVATE KEY");
        let pkcs8 = wrap_pkcs1_in_pkcs8(&der);
        ring::signature::RsaKeyPair::from_pkcs8(&pkcs8).expect("wrapped key parses");
        assert!(parse_pem(b"no headers here").is_err());
        assert!(parse_pem(b"-----BEGIN FOO-----\n\n-----END FOO-----\n").is_err());
    }

    /// The App JWT carries the right claims and verifies under the fixture
    /// key; a tampered message does not.
    #[test]
    fn app_jwt_signs_and_verifies() {
        let jwt = app_jwt(12345, TEST_PKCS1_PEM.as_bytes()).expect("jwt mints");
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let claims: serde_json::Value =
            serde_json::from_slice(&B64URL.decode(parts[1]).expect("claims decode"))
                .expect("claims json");
        assert_eq!(claims["iss"], serde_json::Value::from("12345"));
        let lifetime = claims["exp"].as_i64().expect("exp") - claims["iat"].as_i64().expect("iat");
        assert_eq!(lifetime, 660, "10-minute window over a 60s skew allowance");
        // Verify against the fixture key's own public half.
        let (_label, der) = parse_pem(TEST_PKCS1_PEM.as_bytes()).expect("fixture parses");
        let key = ring::signature::RsaKeyPair::from_pkcs8(&wrap_pkcs1_in_pkcs8(&der))
            .expect("fixture opens");
        let comps = ring::signature::RsaPublicKeyComponents::<Vec<u8>>::from(key.public());
        let spki = rsapublickey_der(&comps.n, &comps.e);
        let message = format!("{}.{}", parts[0], parts[1]);
        let sig = B64URL.decode(parts[2]).expect("sig decode");
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            &spki,
        )
        .verify(message.as_bytes(), &sig)
        .expect("signature verifies");
        let bad = format!("{}.{}", parts[0], "e30");
        assert!(
            ring::signature::UnparsedPublicKey::new(
                &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                rsapublickey_der(&comps.n, &comps.e),
            )
            .verify(bad.as_bytes(), &sig)
            .is_err(),
            "a tampered message must not verify"
        );
    }

    /// RSAPublicKey DER (what `UnparsedPublicKey` verifies against) from the
    /// big-endian modulus + exponent. Test-only.
    fn rsapublickey_der(n: &[u8], e: &[u8]) -> Vec<u8> {
        fn integer(x: &[u8]) -> Vec<u8> {
            let mut x = x.to_vec();
            while x.first() == Some(&0) && x.len() > 1 {
                x.remove(0);
            }
            if x.first().is_some_and(|b| b & 0x80 != 0) {
                x.insert(0, 0);
            }
            let mut out = vec![0x02];
            out.extend_from_slice(&der_len(x.len()));
            out.extend_from_slice(&x);
            out
        }
        let mut body = integer(n);
        body.extend_from_slice(&integer(e));
        let mut out = vec![0x30];
        out.extend_from_slice(&der_len(body.len()));
        out.extend_from_slice(&body);
        out
    }

    /// Test-only RSA fixture (PKCS#1, generated for these tests — never a
    /// real credential).
    pub(super) const TEST_PKCS1_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAoxQaQQ/jP0bgtIb6X2huumiSvDwz6VPG7z0+pVqFbcFSXoIQ\nomBBTY8DonrpA4arrk1dGUdN0Lemgs3FBw0Zo+Afz/U+4gWZ4LPlvI5+cla+veyv\nKZwLPm/3arDdY43EVAyPzvNEZErZoVDzFkoP/tyZzKQ6iwcRv/juy1JPl0Am00qG\neJvYgQSRkX03mBFrf6Jvk/Yq9+As/MBkS357EjWN5z4RIpC+kWRmDSS8K1CKsODp\nkIA7BA6SZFZpNK2hBX8PNtEC8mrquT73kNCEmmD8g81RW9CNXCJyKozjXGMPgo6S\n7ep4wut4DrmeDjg2B1KUG33PSoHJXuqrxB4NawIDAQABAoIBABgG6wlWpb+Eb1tZ\nycN117PyRVr42cMmZe3eDaqqKB+Fd1/Xn6DKOBo3wywqGhu8DfPBOpbHXoEtFcTk\nPAPFG9fSZTgsD4bt6//jMYAy/xFUk4eDEERmqnIZaBAu8nzA/eyjlH/uxU8A3N4Q\n1wfxLeMkgyqCBeLG+LKv+BWP0TcyRG2RUSGZmRZI1SFenmXhwiKEBR+hGEKMkS3X\nsmNTFkqyQiGG4lowrHUcVJBl13DDdwpVEhoAIx2cWfhEBUsPnM0GMx4G2LlEG3C8\nQHbTYZNXixTPfVlA5wGjUmHZXuVaYhxGp6Y7UMd55Gkx5YRwA8rLBhFmBsPr+8mM\npzfl0G0CgYEA0IaNFgDErYCaQR38FlSxmtdQTG28/TkfyUizBpbzVzDwFT/cceCW\n2EhAtAN5hh2nFketF7NQzNn4uosrHLnFod3RBqPwP4kT1/xRdTkl1DBqEt17B0Kg\npxTQInq0d59c7XY5AFggenKuBMwXujGU4g5AC2HtIGR452Ehd+hbJCUCgYEAyDTF\nSUIljBEf7Cq1M8Fv2suxdq+nXzNIZ9iZONfwNiF2Djmnl3qP2sazBGowoE3BAMTY\nIM6y3yUnpghe1B7CniatP2Qfy2Sm40+1fwtELmdzlc/y1NzVaha05bmrnx0VoWjt\nLEJCDOjfSQzUlu1Ux1sbbaPYM16X86gYRNe+bk8CgYA6E8+Fuk8M981+p2hHm+0f\ncCqYLtQ9PsTAnfPmuPIrbaDgejneqau5r13+BR26odWgmfP2ruWpOGhTJGGsjX0i\n2RHXpJ9MQtR5CnhxiqojkBxrBq62VfNCtcRGZiCPVJ5gMNYtZ14cXIZlJabSH+8U\nit2BjhOqOvGFmALnT5ra1QKBgQC5xZ27GJHWop1Ie2igmcG8+H23b86S2/c3xRiI\nUncnA22UTZNhT+zkSLQcSJzOYtfQatdRufrobIWZ3vJ/Sfu03Jat165ZARCKpI/5\nTu75UC1EuizNsAyn4GIDOIIzpr1HhSFujBzV9dAa7LjnQ1oDklqlJf+byw6cnUHH\nv5mIqQKBgQCDTLYFTzDUWsGvjlyw4cNYoSPTbi8o11TtxbjGdfUypzE9Ul9YeCTC\n6NXcM3dn8ltnxbe3eUw3WOssl9/805EzgSQzpmARUaAf7x7sn8mL4bxZdNgr2OOC\nYNRU6Csw7sKyT7HbTUUxwBlmuhZTo531r/d886ud62A482J5B/1hUg==\n-----END RSA PRIVATE KEY-----\n";
}
