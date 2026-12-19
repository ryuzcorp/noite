//! Reference-based garbage collection for the Void upload CAS.
//!
//! Blobs under `void-uploads/cas/{w,a}/…` are content-addressed and shared:
//! worker modules, original-source archives and assets. Upload rows expire
//! after 30 minutes and deployment rows leave `target_deployment`, but the
//! object-store blobs used to stay forever. This sweep lists the CAS prefix
//! (paginated, bounded per tick), protects every key referenced by a live
//! `target_deployment` (including rollback candidates), an unexpired upload
//! row, an unexpired finalize pin, or an unexpired store-staging batch, and
//! deletes only unreferenced objects older than the retention window.
//!
//! ## Race safety
//!
//! Two writers can create a live reference while the GC is looking at an old
//! copy of the database:
//!
//! - a fresh PUT of a hash (its upload row was inserted before the PUT);
//! - a deploy finalizing a staged hash (it pins the keys before reading).
//!
//! Every CAS write/delete takes the same per-key async lock ([`lock_cas_key`]);
//! the GC's final check and delete happen under that lock, after re-reading
//! the live reference tables. A PUT writes only after its unexpired upload
//! row exists, and a finalize inserts its pin under the key lock before
//! reading bytes, so whichever side wins the lock, a referenced blob can
//! never be deleted out from under the reference. Pins are durable rows with
//! an expiry, so a crashed deploy cannot pin a key forever.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use crate::config::Config;
use crate::host::s3;
use crate::models::parse_time;

use super::asset_fallback::manifest_asset_keys;
use super::deploy::{asset_key, legacy_worker_key, worker_key};

/// Prefix of every Void CAS object (per-project modules/assets and the legacy
/// global worker-module keys).
pub(crate) const CAS_PREFIX: &str = "void-uploads/cas/";

/// How long a finalize pin stays valid if the deploy crashes before clearing
/// it. Longer than the longest deploy staging path but short enough that a
/// dead process does not delay reclamation for days.
pub(crate) const CAS_PIN_TTL_SECS: i64 = 2 * 3600;

/// Objects scanned per LIST page.
const GC_PAGE_KEYS: usize = 1000;
/// LIST pages one tick may walk: keeps each pass bounded even with a very
/// large CAS prefix; the persisted continuation resumes on the next tick.
const GC_LIST_PAGES_PER_TICK: usize = 4;

/// Per-key CAS mutation locks. `Weak` entries let the map drop keys nobody
/// holds once it grows, so a process touching many fresh hashes does not
/// retain an entry for every hash forever.
static CAS_LOCKS: LazyLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Serializes a CAS object's write / pin / delete critical section against
/// the GC's final check-and-delete of the same key.
pub(crate) async fn lock_cas_key(key: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut map = CAS_LOCKS.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() > 512 {
            map.retain(|_, weak| weak.strong_count() > 0);
        }
        if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
            existing
        } else {
            let entry = Arc::new(tokio::sync::Mutex::new(()));
            map.insert(key.to_string(), Arc::downgrade(&entry));
            entry
        }
    };
    lock.lock_owned().await
}

fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What a CAS key names: the GC derives the project (for metrics and
/// references) and the digest form it protects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CasKey {
    /// `void-uploads/cas/w/{project}/{sha256}`: per-project module or
    /// original sources.
    Worker { project: String, digest: String },
    /// `void-uploads/cas/a/{project}/{blake3}`: per-project asset.
    Asset { project: String, digest: String },
    /// `void-uploads/cas/w/{sha256}`: pre-1.15 global Worker module key.
    LegacyWorker { digest: String },
    /// Anything else under the prefix: never deleted.
    Unknown,
}

impl CasKey {
    pub(crate) fn project(&self) -> Option<&str> {
        match self {
            CasKey::Worker { project, .. } | CasKey::Asset { project, .. } => Some(project),
            CasKey::LegacyWorker { .. } | CasKey::Unknown => None,
        }
    }
}

pub(crate) fn parse_cas_key(key: &str) -> CasKey {
    if let Some(rest) = key.strip_prefix("void-uploads/cas/w/") {
        if let Some((project, digest)) = rest.split_once('/') {
            if !project.is_empty() && !project.contains('/') && is_lower_hex(digest, 64) {
                return CasKey::Worker {
                    project: project.to_string(),
                    digest: digest.to_string(),
                };
            }
        } else if is_lower_hex(rest, 64) {
            return CasKey::LegacyWorker {
                digest: rest.to_string(),
            };
        }
    } else if let Some(rest) = key.strip_prefix("void-uploads/cas/a/") {
        if let Some((project, digest)) = rest.split_once('/') {
            if !project.is_empty() && !project.contains('/') && is_lower_hex(digest, 32) {
                return CasKey::Asset {
                    project: project.to_string(),
                    digest: digest.to_string(),
                };
            }
        }
    }
    CasKey::Unknown
}

/// SQL predicate for a live deployment attempt left by a pre-308 build:
/// it has no `void_deployment_blob` rows and no newer attempt on the same
/// target has recorded blob rows (a post-308 redeploy supersedes it). Such
/// attempts may still reference their project's worker modules through
/// dedup/finalize even though their module hashes were never stored.
const PRE308_ATTEMPT_PREDICATE: &str = "\
    NOT EXISTS (SELECT 1 FROM void_deployment_blob b WHERE b.deployment_id = d.id) \
    AND NOT EXISTS ( \
        SELECT 1 FROM target_deployment d2 \
        WHERE d2.target_id = d.target_id AND d2.generation > d.generation \
          AND EXISTS (SELECT 1 FROM void_deployment_blob b2 WHERE b2.deployment_id = d2.id) \
    )";

/// Pin the given CAS keys before a deploy reads them. The insert and the
/// GC's recheck/delete share [`lock_cas_key`], closing the race where the GC
/// deletes a blob between the reference lookup and the pin write. `owner` is
/// one token per deploy invocation; clearing one deploy's pins never removes
/// another deploy's pin on the same key.
pub(crate) async fn pin_cas_keys(
    pool: &SqlitePool,
    owner: &str,
    keys: &[String],
) -> sqlx::Result<()> {
    let expires = (Utc::now() + chrono::Duration::seconds(CAS_PIN_TTL_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut seen = HashSet::new();
    for key in keys {
        if !seen.insert(key.as_str()) {
            continue;
        }
        let _guard = lock_cas_key(key).await;
        sqlx::query(
            "INSERT INTO void_cas_pin (object_key, owner, expires_at) VALUES (?, ?, ?) \
             ON CONFLICT(object_key, owner) DO UPDATE SET expires_at = excluded.expires_at",
        )
        .bind(key)
        .bind(owner)
        .bind(&expires)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Clear this deploy's pins after it recorded its references (or failed).
/// Best-effort: an expired pin is swept by the next GC pass anyway.
pub(crate) async fn clear_cas_pins(pool: &SqlitePool, owner: &str, keys: &[String]) {
    let mut seen = HashSet::new();
    for key in keys {
        if !seen.insert(key.as_str()) {
            continue;
        }
        let _ = sqlx::query("DELETE FROM void_cas_pin WHERE object_key = ? AND owner = ?")
            .bind(key)
            .bind(owner)
            .execute(pool)
            .await;
    }
}

/// Upload-row object key for an unexpired row (the staged-upload protection).
fn upload_row_key(
    project: &str,
    kind: &str,
    store: i64,
    blake3: Option<&str>,
    sha256: Option<&str>,
) -> Option<String> {
    match kind {
        "asset" => blake3.map(|digest| asset_key(project, digest)),
        "worker" => sha256.map(|digest| {
            if store != 0 {
                worker_key(project, digest)
            } else {
                legacy_worker_key(digest)
            }
        }),
        _ => None,
    }
}

/// Whether a live pre-308 attempt's asset manifest names one asset key.
async fn manifest_references_asset(
    pool: &SqlitePool,
    project: &str,
    digest: &str,
) -> sqlx::Result<bool> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT m.asset_manifest_json FROM void_deployment_meta m \
         JOIN target_deployment d ON d.id = m.deployment_id \
         JOIN deployment_target t ON t.id = d.target_id \
         WHERE t.app_id = ? \
           AND NOT EXISTS (SELECT 1 FROM void_deployment_blob b WHERE b.deployment_id = d.id)",
    )
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().any(|(manifest_json,)| {
        manifest_asset_keys(project, manifest_json)
            .iter()
            .any(|key| key == &asset_key(project, digest))
    }))
}

/// The live reference snapshot for one sweep pass (plus the dynamic per-key
/// recheck in [`key_referenced_now`]).
struct Refs {
    keys: HashSet<String>,
    staging_projects: HashSet<String>,
    pre308_projects: HashSet<String>,
    pre308_legacy: bool,
}

impl Refs {
    fn referenced(&self, key: &str, parsed: &CasKey) -> bool {
        if self.keys.contains(key) {
            return true;
        }
        match parsed {
            CasKey::Worker { project, .. } if self.pre308_projects.contains(project) => {
                return true
            }
            CasKey::LegacyWorker { .. } if self.pre308_legacy => return true,
            _ => {}
        }
        parsed
            .project()
            .is_some_and(|project| self.staging_projects.contains(project))
    }
}

async fn load_references(pool: &SqlitePool, cfg: &Config, now: &str) -> sqlx::Result<Refs> {
    let mut keys = HashSet::new();

    // Explicit deployment blob references, only for attempts that still
    // exist in target_deployment (a deleted target/app drops its row).
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT b.object_key FROM void_deployment_blob b \
         JOIN target_deployment d ON d.id = b.deployment_id",
    )
    .fetch_all(pool)
    .await?;
    keys.extend(rows.into_iter().map(|(key,)| key));

    // Existing deployments record original sources in their own table;
    // derive the project-scoped key from the joining target's app.
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT t.app_id, o.sha256 FROM void_original_sources o \
         JOIN target_deployment d ON d.id = o.deployment_id \
         JOIN deployment_target t ON t.id = d.target_id",
    )
    .fetch_all(pool)
    .await?;
    for (app_id, sha256) in rows {
        keys.insert(worker_key(&app_id, &sha256));
    }

    // Only pre-308 attempts need their asset manifest parsed: post-308
    // finalizes recorded every asset key in void_deployment_blob.
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT t.app_id, m.asset_manifest_json FROM void_deployment_meta m \
         JOIN target_deployment d ON d.id = m.deployment_id \
         JOIN deployment_target t ON t.id = d.target_id \
         WHERE NOT EXISTS (SELECT 1 FROM void_deployment_blob b WHERE b.deployment_id = d.id)",
    )
    .fetch_all(pool)
    .await?;
    for (app_id, manifest_json) in rows {
        keys.extend(manifest_asset_keys(&app_id, &manifest_json));
    }

    // Pins for the hashed-asset fallback: assets referenced by recent
    // previous deployments of each target stay readable for pages loaded
    // before a cutover (Void design doc 0096).
    let cutoff = super::asset_fallback::fallback_cutoff(cfg);
    keys.extend(
        super::asset_fallback::recent_fallback_asset_keys(
            pool,
            cfg.void_asset_fallback_deploys,
            &cutoff,
        )
        .await?,
    );

    // Unexpired staged uploads (any row, received or still awaiting its PUT).
    type UploadRow = (String, String, i64, Option<String>, Option<String>);
    let rows: Vec<UploadRow> = sqlx::query_as(
        "SELECT project_id, kind, store, blake3, sha256 FROM void_upload WHERE expires_at > ?",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    for (project, kind, store, blake3, sha256) in rows {
        if let Some(key) =
            upload_row_key(&project, &kind, store, blake3.as_deref(), sha256.as_deref())
        {
            keys.insert(key);
        }
    }

    // Finalize pins: any owner's unexpired row protects the key.
    let pins: Vec<(String,)> =
        sqlx::query_as("SELECT DISTINCT object_key FROM void_cas_pin WHERE expires_at > ?")
            .bind(now)
            .fetch_all(pool)
            .await?;
    keys.extend(pins.into_iter().map(|(key,)| key));

    // A store batch that is still valid may finalize an existing module the
    // upload-urls call found already stored, so protect the project's blobs
    // until the batch expires.
    let staging_projects: HashSet<String> =
        sqlx::query_scalar("SELECT project_id FROM void_worker_store_staging WHERE expires_at > ?")
            .bind(now)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();

    // Pre-308 live attempts have no recorded module hashes: protect their
    // project's worker keys (and legacy global worker keys anywhere) until a
    // post-308 deployment on the same target supersedes them.
    let pre308_projects: HashSet<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT DISTINCT t.app_id FROM target_deployment d \
         JOIN deployment_target t ON t.id = d.target_id \
         WHERE {PRE308_ATTEMPT_PREDICATE}"
    )))
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let pre308_legacy: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT 1 FROM target_deployment d WHERE {PRE308_ATTEMPT_PREDICATE})"
    )))
    .fetch_one(pool)
    .await?;

    Ok(Refs {
        keys,
        staging_projects,
        pre308_projects,
        pre308_legacy: pre308_legacy != 0,
    })
}

/// Last-moment reference check under the key lock (patterned on the dynamic
/// inputs a concurrent request can add). Live deployment references, pins,
/// upload rows and staging batches are all re-read.
async fn key_referenced_now(
    pool: &SqlitePool,
    cfg: &Config,
    key: &str,
    parsed: &CasKey,
    now: &str,
) -> sqlx::Result<bool> {
    let live: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM void_deployment_blob b \
         JOIN target_deployment d ON d.id = b.deployment_id \
         WHERE b.object_key = ? LIMIT 1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    if live.is_some() {
        return Ok(true);
    }
    let pinned: Option<(i64,)> =
        sqlx::query_as("SELECT 1 FROM void_cas_pin WHERE object_key = ? AND expires_at > ?")
            .bind(key)
            .bind(now)
            .fetch_optional(pool)
            .await?;
    if pinned.is_some() {
        return Ok(true);
    }
    match parsed {
        CasKey::Worker { project, digest } => {
            let upload: Option<(i64,)> = sqlx::query_as(
                "SELECT 1 FROM void_upload \
                 WHERE kind = 'worker' AND store != 0 AND project_id = ? AND sha256 = ? \
                   AND expires_at > ? LIMIT 1",
            )
            .bind(project)
            .bind(digest)
            .bind(now)
            .fetch_optional(pool)
            .await?;
            if upload.is_some() {
                return Ok(true);
            }
            let staging: Option<(i64,)> = sqlx::query_as(
                "SELECT 1 FROM void_worker_store_staging \
                 WHERE project_id = ? AND expires_at > ? LIMIT 1",
            )
            .bind(project)
            .bind(now)
            .fetch_optional(pool)
            .await?;
            if staging.is_some() {
                return Ok(true);
            }
            let original: Option<(i64,)> = sqlx::query_as(
                "SELECT 1 FROM void_original_sources o \
                 JOIN target_deployment d ON d.id = o.deployment_id \
                 JOIN deployment_target t ON t.id = d.target_id \
                 WHERE o.sha256 = ? AND t.app_id = ? LIMIT 1",
            )
            .bind(digest)
            .bind(project)
            .fetch_optional(pool)
            .await?;
            if original.is_some() {
                return Ok(true);
            }
            let pre308: Option<(i64,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT 1 FROM target_deployment d \
                 JOIN deployment_target t ON t.id = d.target_id \
                 WHERE t.app_id = ? AND {PRE308_ATTEMPT_PREDICATE} LIMIT 1"
            )))
            .bind(project)
            .fetch_optional(pool)
            .await?;
            Ok(pre308.is_some())
        }
        CasKey::LegacyWorker { digest } => {
            let upload: Option<(i64,)> = sqlx::query_as(
                "SELECT 1 FROM void_upload \
                 WHERE kind = 'worker' AND store = 0 AND sha256 = ? AND expires_at > ? LIMIT 1",
            )
            .bind(digest)
            .bind(now)
            .fetch_optional(pool)
            .await?;
            if upload.is_some() {
                return Ok(true);
            }
            let pre308: Option<(i64,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT 1 FROM target_deployment d WHERE {PRE308_ATTEMPT_PREDICATE} LIMIT 1"
            )))
            .fetch_optional(pool)
            .await?;
            Ok(pre308.is_some())
        }
        CasKey::Asset { project, digest } => {
            let upload: Option<(i64,)> = sqlx::query_as(
                "SELECT 1 FROM void_upload \
                 WHERE kind = 'asset' AND project_id = ? AND blake3 = ? AND expires_at > ? \
                 LIMIT 1",
            )
            .bind(project)
            .bind(digest)
            .bind(now)
            .fetch_optional(pool)
            .await?;
            if upload.is_some() {
                return Ok(true);
            }
            let staging: Option<(i64,)> = sqlx::query_as(
                "SELECT 1 FROM void_worker_store_staging \
                 WHERE project_id = ? AND expires_at > ? LIMIT 1",
            )
            .bind(project)
            .bind(now)
            .fetch_optional(pool)
            .await?;
            if staging.is_some() {
                return Ok(true);
            }
            if manifest_references_asset(pool, project, digest).await? {
                return Ok(true);
            }
            let cutoff = super::asset_fallback::fallback_cutoff(cfg);
            super::asset_fallback::recent_fallback_references_asset(
                pool,
                project,
                digest,
                cfg.void_asset_fallback_deploys,
                &cutoff,
            )
            .await
        }
        CasKey::Unknown => Ok(true),
    }
}

/// Delete one CAS object unless it is referenced right now. Takes the key
/// lock, re-checks, deletes, and bumps the hourly GC counters. Returns
/// whether the object was deleted.
pub(crate) async fn delete_unreferenced_key(
    cfg: &Config,
    pool: &SqlitePool,
    key: &str,
    parsed: &CasKey,
    size: u64,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let _guard = lock_cas_key(key).await;
    let now_s = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    if key_referenced_now(pool, cfg, key, parsed, &now_s).await? {
        return Ok(false);
    }
    s3::s3_delete_key(cfg, key).await?;
    if let Some(project) = parsed.project() {
        let bytes = size.min(i64::MAX as u64) as i64;
        let hour = now.format("%Y-%m-%dT%H:00:00Z").to_string();
        sqlx::query(
            "INSERT OR IGNORE INTO void_cas_usage (project_id, updated_at) \
             SELECT ?, ? WHERE EXISTS (SELECT 1 FROM app WHERE id = ?)",
        )
        .bind(project)
        .bind(&now_s)
        .bind(project)
        .execute(pool)
        .await?;
        sqlx::query(
            "UPDATE void_cas_usage \
             SET deleted_blobs = deleted_blobs + 1, deleted_bytes = deleted_bytes + ?, \
                 updated_at = ? \
             WHERE project_id = ?",
        )
        .bind(bytes)
        .bind(&now_s)
        .bind(project)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO void_cas_gc_hour (project_id, bucket_hour, blobs, bytes) \
             VALUES (?, ?, 1, ?) \
             ON CONFLICT(project_id, bucket_hour) DO UPDATE SET \
               blobs = blobs + 1, bytes = bytes + excluded.bytes",
        )
        .bind(project)
        .bind(&hour)
        .bind(bytes)
        .execute(pool)
        .await?;
    }
    Ok(true)
}

/// Remove rows that can no longer reference anything: expired staged
/// uploads/staging/pins, metadata for deployments no longer present in
/// `target_deployment` (deleted apps, deleted preview targets, pruned
/// attempts), and projects that no longer exist. Deleting the metadata rows
/// is what lets a subsequent sweep release their blobs. `NOT EXISTS` keeps
/// every delete on an indexed primary key rather than a full-table `NOT IN`
/// scan.
pub(crate) async fn prune_orphan_rows(pool: &SqlitePool, now: &str) -> sqlx::Result<()> {
    for sql in [
        "DELETE FROM void_upload WHERE expires_at <= ?",
        "DELETE FROM void_worker_store_staging WHERE expires_at <= ?",
        "DELETE FROM void_cas_pin WHERE expires_at <= ?",
    ] {
        sqlx::query(sql).bind(now).execute(pool).await?;
    }
    for sql in [
        "DELETE FROM void_deploy_event WHERE NOT EXISTS (\
           SELECT 1 FROM target_deployment d WHERE d.id = void_deploy_event.deployment_id)",
        "DELETE FROM void_deployment_meta WHERE NOT EXISTS (\
           SELECT 1 FROM target_deployment d WHERE d.id = void_deployment_meta.deployment_id)",
        "DELETE FROM void_original_sources WHERE NOT EXISTS (\
           SELECT 1 FROM target_deployment d WHERE d.id = void_original_sources.deployment_id)",
        "DELETE FROM void_deployment_blob WHERE NOT EXISTS (\
           SELECT 1 FROM target_deployment d WHERE d.id = void_deployment_blob.deployment_id)",
        "DELETE FROM void_project WHERE NOT EXISTS (\
           SELECT 1 FROM app a WHERE a.id = void_project.app_id)",
        "DELETE FROM void_cas_usage WHERE NOT EXISTS (\
           SELECT 1 FROM app a WHERE a.id = void_cas_usage.project_id)",
    ] {
        sqlx::query(sql).execute(pool).await?;
    }
    Ok(())
}

/// Orphan-only pass used by the reconcile loop when the CAS GC is disabled
/// (`RUNNER_VOID_CAS_GC_S=0`) and by the deploy-path prune. Old
/// `void_cas_gc_hour` rows are pruned with the other hourly counters by
/// `db::metrics::prune_app_hours`.
pub(crate) async fn prune_orphans(pool: &SqlitePool) -> sqlx::Result<()> {
    let now_s = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    prune_orphan_rows(pool, &now_s).await
}

async fn read_cursor(pool: &SqlitePool) -> sqlx::Result<Option<String>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT continuation FROM void_cas_gc_state WHERE id = 1")
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(continuation,)| continuation))
}

async fn write_cursor(
    pool: &SqlitePool,
    continuation: Option<&str>,
    now: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO void_cas_gc_state (id, continuation, updated_at) VALUES (1, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET continuation = excluded.continuation, updated_at = excluded.updated_at",
    )
    .bind(continuation)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProjectGc {
    pub(crate) deleted_blobs: usize,
    pub(crate) deleted_bytes: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcReport {
    pub pages: usize,
    pub examined: usize,
    pub deleted_blobs: usize,
    pub deleted_bytes: u64,
    pub cycle_complete: bool,
    pub per_project: HashMap<String, ProjectGc>,
}

/// One bounded GC pass. Walks at most [`GC_LIST_PAGES_PER_TICK`] LIST pages
/// and deletes at most `cfg.void_cas_gc_batch` objects; a pass that hits the
/// deletion batch mid-page keeps that page's start continuation so the next
/// tick retries it instead of skipping the remaining candidates. Inventory
/// accumulates in the staged columns and swaps into the published gauges only
/// when a full listing cycle completes.
pub async fn sweep(pool: &SqlitePool, cfg: &Config) -> anyhow::Result<GcReport> {
    let now = Utc::now();
    let now_s = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    prune_orphan_rows(pool, &now_s).await?;
    let refs = load_references(pool, cfg, &now_s).await?;

    let mut continuation = read_cursor(pool).await?;
    if continuation.is_none() {
        sqlx::query("UPDATE void_cas_usage SET staged_blobs = 0, staged_bytes = 0, updated_at = ?")
            .bind(&now_s)
            .execute(pool)
            .await?;
        write_cursor(pool, None, &now_s).await?;
    }

    let retention_s = cfg.void_cas_retention_s.min(i64::MAX as u64) as i64;
    let retention = chrono::Duration::seconds(retention_s);
    let batch = cfg.void_cas_gc_batch.max(1);
    let mut report = GcReport::default();
    let mut deleted_this_tick = 0usize;

    for _ in 0..GC_LIST_PAGES_PER_TICK {
        let page_start = continuation.clone();
        let page = tokio::time::timeout(
            Duration::from_secs(25),
            s3::s3_list_page(
                cfg,
                &cfg.s3_bucket,
                CAS_PREFIX,
                None,
                GC_PAGE_KEYS,
                continuation.as_deref(),
            ),
        )
        .await
        .context("void CAS GC list timed out")??;
        report.pages += 1;

        let mut inventory: HashMap<String, (i64, i64)> = HashMap::new();
        let mut candidates: Vec<(String, CasKey, u64)> = Vec::new();
        for object in &page.objects {
            report.examined += 1;
            let parsed = parse_cas_key(&object.key);
            if let Some(project) = parsed.project() {
                let entry = inventory.entry(project.to_string()).or_insert((0, 0));
                entry.0 += 1;
                entry.1 = entry
                    .1
                    .saturating_add(object.size.min(i64::MAX as u64) as i64);
            }
            let old_enough = parse_time(&object.last_modified)
                .map(|modified| now.signed_duration_since(modified) >= retention)
                .unwrap_or(false);
            if !old_enough
                || matches!(parsed, CasKey::Unknown)
                || refs.referenced(&object.key, &parsed)
            {
                continue;
            }
            candidates.push((object.key.clone(), parsed, object.size));
        }

        let mut page_deleted: HashMap<String, (i64, i64)> = HashMap::new();
        let mut processed_all = true;
        for (key, parsed, size) in candidates {
            if deleted_this_tick >= batch {
                processed_all = false;
                break;
            }
            if delete_unreferenced_key(cfg, pool, &key, &parsed, size, now).await? {
                deleted_this_tick += 1;
                report.deleted_blobs += 1;
                report.deleted_bytes = report.deleted_bytes.saturating_add(size);
                if let Some(project) = parsed.project() {
                    let entry = report.per_project.entry(project.to_string()).or_default();
                    entry.deleted_blobs += 1;
                    entry.deleted_bytes = entry.deleted_bytes.saturating_add(size);
                    let page_entry = page_deleted.entry(project.to_string()).or_insert((0, 0));
                    page_entry.0 += 1;
                    page_entry.1 = page_entry
                        .1
                        .saturating_add(size.min(i64::MAX as u64) as i64);
                }
            }
        }

        if !processed_all {
            // Batch stopped mid-page: retry this page next tick so the
            // candidates after the batch limit are not skipped. Do not count
            // this page's inventory yet; the retry will list what remains.
            write_cursor(pool, page_start.as_deref(), &now_s).await?;
            break;
        }

        for (project, (blobs, bytes)) in inventory {
            let (deleted_blobs, deleted_bytes) =
                page_deleted.get(&project).copied().unwrap_or((0, 0));
            let net_blobs = (blobs - deleted_blobs).max(0);
            let net_bytes = (bytes - deleted_bytes).max(0);
            sqlx::query(
                "INSERT INTO void_cas_usage \
                 (project_id, staged_blobs, staged_bytes, updated_at) \
                 SELECT ?, ?, ?, ? WHERE EXISTS (SELECT 1 FROM app WHERE id = ?) \
                 ON CONFLICT(project_id) DO UPDATE SET \
                   staged_blobs = staged_blobs + excluded.staged_blobs, \
                   staged_bytes = staged_bytes + excluded.staged_bytes, \
                   updated_at = excluded.updated_at",
            )
            .bind(&project)
            .bind(net_blobs)
            .bind(net_bytes)
            .bind(&now_s)
            .bind(&project)
            .execute(pool)
            .await?;
        }

        continuation = page.next;
        write_cursor(pool, continuation.as_deref(), &now_s).await?;
        if continuation.is_none() {
            sqlx::query(
                "UPDATE void_cas_usage \
                 SET blobs = staged_blobs, bytes = staged_bytes, updated_at = ?",
            )
            .bind(&now_s)
            .execute(pool)
            .await?;
            report.cycle_complete = true;
            break;
        }
        if deleted_this_tick >= batch {
            break;
        }
    }

    for (project, deleted) in &report.per_project {
        tracing::info!(
            project = %project,
            deleted_blobs = deleted.deleted_blobs,
            deleted_bytes = deleted.deleted_bytes,
            "void CAS GC deleted orphaned blobs"
        );
    }
    if report.deleted_blobs > 0 {
        tracing::info!(
            deleted_blobs = report.deleted_blobs,
            deleted_bytes = report.deleted_bytes,
            pages = report.pages,
            "void CAS GC pass"
        );
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use crate::config::config_for_tests;
    use crate::models::now_iso;
    use crate::testutil::spawn_stateful_s3_stub;

    type Objects = Arc<Mutex<BTreeMap<String, String>>>;

    fn rfc(time: DateTime<Utc>) -> String {
        time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    async fn test_env() -> (SqlitePool, Config, Objects) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(include_str!("../../../schema.sql"))
            .execute(&pool)
            .await
            .expect("base schema");
        crate::deployment_target::store::apply_schema(&pool)
            .await
            .expect("targets schema");
        super::super::schema::apply_schema(&pool)
            .await
            .expect("void schema");
        let (endpoint, objects) = spawn_stateful_s3_stub().await;
        let mut cfg = config_for_tests();
        cfg.s3_endpoint = endpoint.clone();
        cfg.s3_public_endpoint = endpoint;
        cfg.s3_bucket = "noite".into();
        cfg.void_cas_retention_s = 1800;
        cfg.void_cas_gc_batch = 250;
        (pool, cfg, objects)
    }

    async fn seed_app(pool: &SqlitePool, app_id: &str, slug: &str) {
        let now = now_iso();
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'g', 's3://noite/fleets/x', ?, ?)",
        )
        .bind(app_id)
        .bind(slug)
        .bind(slug)
        .bind(slug)
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await
        .expect("app row");
    }

    async fn seed_target_and_deployment(
        pool: &SqlitePool,
        app_id: &str,
        target_id: &str,
        deployment_id: &str,
        generation: i64,
    ) {
        let now = now_iso();
        sqlx::query(
            "INSERT OR IGNORE INTO deployment_target \
             (id, app_id, kind, source_ref, created_at, updated_at) \
             VALUES (?, ?, 'production', 'production', ?, ?)",
        )
        .bind(target_id)
        .bind(app_id)
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await
        .expect("target row");
        sqlx::query(
            "INSERT INTO target_deployment \
             (id, target_id, generation, sha, intent, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'sha', 'deploy', 'serving', ?, ?)",
        )
        .bind(deployment_id)
        .bind(target_id)
        .bind(generation)
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await
        .expect("deployment row");
    }

    async fn record_blob(pool: &SqlitePool, deployment_id: &str, app_id: &str, key: &str) {
        sqlx::query(
            "INSERT INTO void_deployment_blob (deployment_id, project_id, object_key, created_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(deployment_id)
        .bind(app_id)
        .bind(key)
        .bind(now_iso())
        .execute(pool)
        .await
        .expect("blob ref");
    }

    fn seed_object(objects: &Objects, key: &str, body: &str, mtime: &str) {
        crate::testutil::seed_s3_object(objects, key, body, Some("application/octet-stream"), &[]);
        crate::testutil::seed_s3_object_mtime(objects, key, mtime);
    }

    fn has(objects: &Objects, key: &str) -> bool {
        objects
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(key)
    }

    fn old_time() -> String {
        rfc(Utc::now() - chrono::Duration::hours(2))
    }

    fn fresh_time() -> String {
        rfc(Utc::now() - chrono::Duration::seconds(30))
    }

    #[test]
    fn cas_keys_parse_scoped_legacy_asset_and_unknown() {
        let worker = worker_key("app_1", &"a".repeat(64));
        assert_eq!(
            parse_cas_key(&worker),
            CasKey::Worker {
                project: "app_1".into(),
                digest: "a".repeat(64),
            }
        );
        let legacy = legacy_worker_key(&"b".repeat(64));
        assert_eq!(
            parse_cas_key(&legacy),
            CasKey::LegacyWorker {
                digest: "b".repeat(64),
            }
        );
        let asset = asset_key("app_2", &"c".repeat(32));
        assert_eq!(
            parse_cas_key(&asset),
            CasKey::Asset {
                project: "app_2".into(),
                digest: "c".repeat(32),
            }
        );
        assert_eq!(parse_cas_key("void-uploads/cas/w/short"), CasKey::Unknown);
        assert_eq!(
            parse_cas_key(&format!("void-uploads/cas/w/app_1/{}", "z".repeat(64))),
            CasKey::Unknown
        );
    }

    /// Acceptance: a blob referenced by a live deployment survives; when its
    /// deployment leaves `target_deployment` past retention the GC deletes
    /// it, while a hash referenced by another live deployment survives.
    /// Per-project inventory and deletion counters are recorded.
    #[tokio::test]
    async fn gc_deletes_unreferenced_blob_after_deployment_leaves_target() {
        let (pool, cfg, objects) = test_env().await;
        seed_app(&pool, "app_1", "void-one").await;
        seed_target_and_deployment(&pool, "app_1", "tgt_1", "dep_live", 1).await;
        seed_target_and_deployment(&pool, "app_1", "tgt_1", "dep_old", 2).await;
        let keep_digest = "a".repeat(64);
        let gone_digest = "b".repeat(64);
        let keep_key = worker_key("app_1", &keep_digest);
        let gone_key = worker_key("app_1", &gone_digest);
        seed_object(&objects, &keep_key, "live-bytes", &old_time());
        seed_object(&objects, &gone_key, "old-bytes", &old_time());
        record_blob(&pool, "dep_live", "app_1", &keep_key).await;
        record_blob(&pool, "dep_old", "app_1", &gone_key).await;

        let report = sweep(&pool, &cfg).await.expect("sweep");
        assert_eq!(report.deleted_blobs, 0, "both attempts are live");
        assert!(has(&objects, &keep_key), "live deployment hash survives");
        assert!(has(&objects, &gone_key), "second live attempt survives");

        // The old attempt leaves target_deployment (rollback window over).
        sqlx::query("DELETE FROM target_deployment WHERE id = 'dep_old'")
            .execute(&pool)
            .await
            .expect("delete attempt");
        let report = sweep(&pool, &cfg).await.expect("sweep");
        assert_eq!(report.deleted_blobs, 1);
        assert_eq!(report.deleted_bytes, "old-bytes".len() as u64);
        assert!(has(&objects, &keep_key), "live hash survives its peer's GC");
        assert!(!has(&objects, &gone_key), "rolled-out hash is deleted");

        let usage: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT blobs, bytes, deleted_blobs, deleted_bytes FROM void_cas_usage \
             WHERE project_id = 'app_1'",
        )
        .fetch_one(&pool)
        .await
        .expect("usage row");
        assert_eq!(
            usage,
            (1, "live-bytes".len() as i64, 1, "old-bytes".len() as i64)
        );
        let gc_rows: (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(blobs), 0), COALESCE(SUM(bytes), 0) FROM void_cas_gc_hour \
             WHERE project_id = 'app_1'",
        )
        .fetch_one(&pool)
        .await
        .expect("gc hour rows");
        assert_eq!(
            gc_rows,
            (1, "old-bytes".len() as i64),
            "GC deletion metered per project-hour"
        );
    }

    /// A fresh orphan survives the retention window; an old blob staged by
    /// an unexpired upload row, held by a finalize pin, referenced by live
    /// original sources, or in a project with an unexpired staging batch
    /// survives too. The plain old orphan is collected.
    #[tokio::test]
    async fn gc_keeps_fresh_staged_pinned_original_and_staging_blobs() {
        let (pool, cfg, objects) = test_env().await;
        seed_app(&pool, "app_1", "void-one").await;
        seed_app(&pool, "app_stage", "void-stage").await;
        seed_target_and_deployment(&pool, "app_1", "tgt_1", "dep_live", 1).await;
        // Post-308 marker: this attempt recorded its references.
        record_blob(&pool, "dep_live", "app_1", "").await;
        let expires = rfc(Utc::now() + chrono::Duration::minutes(30));

        let fresh_digest = "11".repeat(32);
        let fresh_key = worker_key("app_1", &fresh_digest);
        seed_object(&objects, &fresh_key, "fresh", &fresh_time());

        let pinned_digest = "22".repeat(32);
        let pinned_key = worker_key("app_1", &pinned_digest);
        seed_object(&objects, &pinned_key, "pinned", &old_time());
        pin_cas_keys(&pool, "owner-a", std::slice::from_ref(&pinned_key))
            .await
            .expect("pin");

        let upload_digest = "33".repeat(32);
        let upload_key = worker_key("app_1", &upload_digest);
        seed_object(&objects, &upload_key, "uploaded", &old_time());
        sqlx::query(
            "INSERT INTO void_upload \
             (token_digest, project_id, kind, store, staging_id, name, md5, sha256, size, created_at, expires_at) \
             VALUES ('tok_store', 'app_1', 'worker', 1, 'stg', 'index.js', ?, ?, 8, ?, ?)",
        )
        .bind("md5")
        .bind(&upload_digest)
        .bind(now_iso())
        .bind(&expires)
        .execute(&pool)
        .await
        .expect("store upload row");

        let legacy_digest = "44".repeat(32);
        let legacy_key = legacy_worker_key(&legacy_digest);
        seed_object(&objects, &legacy_key, "legacy", &old_time());
        sqlx::query(
            "INSERT INTO void_upload \
             (token_digest, project_id, kind, store, staging_id, name, sha256, size, created_at, expires_at) \
             VALUES ('tok_legacy', 'app_1', 'worker', 0, 'stg', 'index.js', ?, 6, ?, ?)",
        )
        .bind(&legacy_digest)
        .bind(now_iso())
        .bind(&expires)
        .execute(&pool)
        .await
        .expect("legacy upload row");

        let stage_digest = "55".repeat(32);
        let stage_key = worker_key("app_stage", &stage_digest);
        seed_object(&objects, &stage_key, "staged", &old_time());
        sqlx::query(
            "INSERT INTO void_worker_store_staging (staging_id, project_id, created_at, expires_at) \
             VALUES ('stg_live', 'app_stage', ?, ?)",
        )
        .bind(now_iso())
        .bind(&expires)
        .execute(&pool)
        .await
        .expect("staging row");

        let original_digest = "66".repeat(32);
        let original_key = worker_key("app_1", &original_digest);
        seed_object(&objects, &original_key, "sources", &old_time());
        sqlx::query(
            "INSERT INTO void_original_sources (deployment_id, sha256, size, created_at) \
             VALUES ('dep_live', ?, 7, ?)",
        )
        .bind(&original_digest)
        .bind(now_iso())
        .execute(&pool)
        .await
        .expect("original sources row");

        let orphan_digest = "77".repeat(32);
        let orphan_key = worker_key("app_1", &orphan_digest);
        seed_object(&objects, &orphan_key, "orphan", &old_time());

        let report = sweep(&pool, &cfg).await.expect("sweep");
        assert_eq!(report.deleted_blobs, 1, "{report:?}");
        assert!(has(&objects, &fresh_key), "fresh blob inside retention");
        assert!(has(&objects, &pinned_key), "finalize pin protects");
        assert!(
            has(&objects, &upload_key),
            "unexpired store upload protects"
        );
        assert!(
            has(&objects, &legacy_key),
            "unexpired legacy upload protects"
        );
        assert!(
            has(&objects, &stage_key),
            "unexpired staging batch protects project"
        );
        assert!(
            has(&objects, &original_key),
            "live deployment original sources protects"
        );
        assert!(
            !has(&objects, &orphan_key),
            "unreferenced old orphan deleted"
        );

        // Once the pin clears, the old pinned blob is collectable.
        clear_cas_pins(&pool, "owner-a", std::slice::from_ref(&pinned_key)).await;
        let report = sweep(&pool, &cfg).await.expect("sweep after pin clear");
        assert_eq!(report.deleted_blobs, 1, "{report:?}");
        assert!(!has(&objects, &pinned_key));
        assert!(has(&objects, &upload_key), "staged upload still unrealized");
    }

    /// Original-sources rows for deployments no longer in target_deployment
    /// are pruned, and their blobs plus blobs of deleted projects are
    /// collected.
    #[tokio::test]
    async fn gc_collects_pruned_original_sources_and_deleted_project_blobs() {
        let (pool, cfg, objects) = test_env().await;
        seed_app(&pool, "app_1", "void-one").await;
        let original_digest = "88".repeat(32);
        let original_key = worker_key("app_1", &original_digest);
        seed_object(&objects, &original_key, "orig", &old_time());
        sqlx::query(
            "INSERT INTO void_original_sources (deployment_id, sha256, size, created_at) \
             VALUES ('dep_pruned', ?, 4, ?)",
        )
        .bind(&original_digest)
        .bind(now_iso())
        .execute(&pool)
        .await
        .expect("original sources row");
        sqlx::query(
            "INSERT INTO void_deployment_meta \
             (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
             VALUES ('dep_pruned', NULL, 's', '{}', 'd', '{}', ?)",
        )
        .bind(now_iso())
        .execute(&pool)
        .await
        .expect("meta row");

        let deleted_digest = "99".repeat(32);
        let deleted_key = worker_key("app_gone", &deleted_digest);
        seed_object(&objects, &deleted_key, "gone", &old_time());

        let report = sweep(&pool, &cfg).await.expect("sweep");
        assert_eq!(report.deleted_blobs, 2, "{report:?}");
        assert!(!has(&objects, &original_key));
        assert!(!has(&objects, &deleted_key));
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM void_original_sources WHERE deployment_id = 'dep_pruned'",
        )
        .fetch_one(&pool)
        .await
        .expect("count");
        assert_eq!(rows, 0, "pruned deployment metadata removed");
    }

    /// Original-sources rows and blobs follow their deployment: a live
    /// deployment keeps its sources while one that left `target_deployment`
    /// has its row pruned and the blob released past retention.
    #[tokio::test]
    async fn gc_original_sources_released_when_deployment_leaves_target() {
        let (pool, cfg, objects) = test_env().await;
        seed_app(&pool, "app_1", "void-one").await;
        seed_target_and_deployment(&pool, "app_1", "tgt_1", "dep_live", 1).await;
        seed_target_and_deployment(&pool, "app_1", "tgt_1", "dep_old", 2).await;
        // Post-308 marker: this attempt recorded its references.
        record_blob(&pool, "dep_live", "app_1", "").await;
        let live_digest = "12".repeat(32);
        let old_digest = "34".repeat(32);
        let live_key = worker_key("app_1", &live_digest);
        let old_key = worker_key("app_1", &old_digest);
        seed_object(&objects, &live_key, "live-sources", &old_time());
        seed_object(&objects, &old_key, "old-sources", &old_time());
        for (deployment, digest, size) in [
            ("dep_live", &live_digest, "live-sources".len() as i64),
            ("dep_old", &old_digest, "old-sources".len() as i64),
        ] {
            sqlx::query(
                "INSERT INTO void_original_sources (deployment_id, sha256, size, created_at) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(deployment)
            .bind(digest)
            .bind(size)
            .bind(now_iso())
            .execute(&pool)
            .await
            .expect("original sources row");
        }

        let report = sweep(&pool, &cfg).await.expect("sweep live rows");
        assert_eq!(report.deleted_blobs, 0, "{report:?}");
        assert!(has(&objects, &live_key));
        assert!(has(&objects, &old_key));

        sqlx::query("DELETE FROM target_deployment WHERE id = 'dep_old'")
            .execute(&pool)
            .await
            .expect("delete rolled-out deployment");
        let report = sweep(&pool, &cfg).await.expect("sweep after rollout");
        assert_eq!(report.deleted_blobs, 1, "{report:?}");
        assert!(has(&objects, &live_key), "live deployment sources survive");
        assert!(!has(&objects, &old_key), "rolled-out sources deleted");
        let live_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM void_original_sources WHERE deployment_id = 'dep_live'",
        )
        .fetch_one(&pool)
        .await
        .expect("live original row");
        let old_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM void_original_sources WHERE deployment_id = 'dep_old'",
        )
        .fetch_one(&pool)
        .await
        .expect("old original row");
        assert_eq!((live_rows, old_rows), (1, 0));
    }

    /// Project isolation: the same digest in two projects lives under
    /// different keys, so a live reference in one project neither protects
    /// an orphan in the other nor is released by it.
    #[tokio::test]
    async fn gc_project_isolation_deletes_only_unreferenced_project_blob() {
        let (pool, cfg, objects) = test_env().await;
        seed_app(&pool, "app_1", "void-one").await;
        seed_app(&pool, "app_2", "void-two").await;
        seed_target_and_deployment(&pool, "app_1", "tgt_1", "dep_live", 1).await;
        let digest = "ab".repeat(32);
        let live_key = worker_key("app_1", &digest);
        let orphan_key = worker_key("app_2", &digest);
        seed_object(&objects, &live_key, "live", &old_time());
        seed_object(&objects, &orphan_key, "orphan", &old_time());
        record_blob(&pool, "dep_live", "app_1", &live_key).await;

        let report = sweep(&pool, &cfg).await.expect("sweep");
        assert_eq!(report.deleted_blobs, 1, "{report:?}");
        assert!(has(&objects, &live_key), "live project blob survives");
        assert!(
            !has(&objects, &orphan_key),
            "other project's orphan deleted"
        );
        let usage: Vec<(String, i64)> =
            sqlx::query_as("SELECT project_id, blobs FROM void_cas_usage ORDER BY project_id")
                .fetch_all(&pool)
                .await
                .expect("usage rows");
        assert_eq!(
            usage,
            vec![("app_1".to_string(), 1), ("app_2".to_string(), 0)]
        );
    }

    /// An expired upload row neither protects its staged blob nor survives
    /// the sweep: past its 30-minute TTL an old staged blob is collected.
    #[tokio::test]
    async fn gc_collects_blob_after_staged_upload_expires() {
        let (pool, cfg, objects) = test_env().await;
        seed_app(&pool, "app_1", "void-one").await;
        let digest = "56".repeat(32);
        let key = worker_key("app_1", &digest);
        seed_object(&objects, &key, "expired", &old_time());
        let expired = rfc(Utc::now() - chrono::Duration::seconds(60));
        sqlx::query(
            "INSERT INTO void_upload \
             (token_digest, project_id, kind, store, staging_id, name, md5, sha256, size, created_at, expires_at) \
             VALUES ('tok_expired', 'app_1', 'worker', 1, 'stg', 'index.js', 'md5', ?, 7, ?, ?)",
        )
        .bind(&digest)
        .bind(now_iso())
        .bind(&expired)
        .execute(&pool)
        .await
        .expect("expired upload row");

        let report = sweep(&pool, &cfg).await.expect("sweep");
        assert_eq!(report.deleted_blobs, 1, "{report:?}");
        assert!(!has(&objects, &key));
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM void_upload")
            .fetch_one(&pool)
            .await
            .expect("upload rows");
        assert_eq!(rows, 0, "expired upload row pruned");
    }

    /// A backlog larger than the batch drains across ticks, never more than
    /// the configured batch per pass.
    #[tokio::test]
    async fn gc_bounded_batch_drains_backlog_across_ticks() {
        let (pool, mut cfg, objects) = test_env().await;
        seed_app(&pool, "app_1", "void-one").await;
        cfg.void_cas_gc_batch = 2;
        let mut keys = Vec::new();
        for i in 0..5u8 {
            let digest = format!("{i:02x}").repeat(32);
            let key = worker_key("app_1", &digest);
            seed_object(&objects, &key, "blob", &old_time());
            keys.push(key);
        }
        let report = sweep(&pool, &cfg).await.expect("sweep 1");
        assert_eq!(report.deleted_blobs, 2);
        let remaining = keys.iter().filter(|key| has(&objects, key)).count();
        assert_eq!(remaining, 3);
        let report = sweep(&pool, &cfg).await.expect("sweep 2");
        assert_eq!(report.deleted_blobs, 2);
        let report = sweep(&pool, &cfg).await.expect("sweep 3");
        assert_eq!(report.deleted_blobs, 1);
        assert!(keys.iter().all(|key| !has(&objects, key)));
    }

    /// A pre-308 live deployment has no blob-reference rows; its project's
    /// worker modules (and legacy global keys anywhere) stay protected until
    /// a post-308 redeploy supersedes it on the same target.
    #[tokio::test]
    async fn gc_protects_pre308_modules_until_post308_redeploy_supersedes() {
        let (pool, cfg, objects) = test_env().await;
        seed_app(&pool, "app_legacy", "void-legacy").await;
        seed_target_and_deployment(&pool, "app_legacy", "tgt_1", "dep_pre", 1).await;
        let module_digest = "ab".repeat(32);
        let module_key = worker_key("app_legacy", &module_digest);
        let legacy_digest = "cd".repeat(32);
        let legacy_key = legacy_worker_key(&legacy_digest);
        seed_object(&objects, &module_key, "legacy-module", &old_time());
        seed_object(&objects, &legacy_key, "legacy-global", &old_time());

        let report = sweep(&pool, &cfg).await.expect("sweep pre-308");
        assert_eq!(report.deleted_blobs, 0, "{report:?}");
        assert!(
            has(&objects, &module_key),
            "pre-308 project worker survives"
        );
        assert!(has(&objects, &legacy_key), "pre-308 global worker survives");

        // A post-308 redeploy (with the reference marker) supersedes it.
        seed_target_and_deployment(&pool, "app_legacy", "tgt_1", "dep_post", 2).await;
        record_blob(&pool, "dep_post", "app_legacy", "").await;
        let report = sweep(&pool, &cfg).await.expect("sweep post-308");
        assert_eq!(report.deleted_blobs, 2, "{report:?}");
        assert!(
            !has(&objects, &module_key),
            "superseded module is collectible"
        );
        assert!(
            !has(&objects, &legacy_key),
            "superseded global key is collectible"
        );
    }

    /// Pin owners are per deploy: clearing one deploy's pin row never removes
    /// another deploy's pin on the same key.
    #[tokio::test]
    async fn pin_owner_clears_only_its_own_rows() {
        let (pool, cfg, objects) = test_env().await;
        seed_app(&pool, "app_1", "void-one").await;
        let digest = "de".repeat(32);
        let key = worker_key("app_1", &digest);
        seed_object(&objects, &key, "pinned-shared", &old_time());
        pin_cas_keys(&pool, "owner-a", std::slice::from_ref(&key))
            .await
            .expect("pin a");
        pin_cas_keys(&pool, "owner-b", std::slice::from_ref(&key))
            .await
            .expect("pin b");
        clear_cas_pins(&pool, "owner-b", std::slice::from_ref(&key)).await;
        let owners: Vec<String> = sqlx::query_scalar(
            "SELECT owner FROM void_cas_pin WHERE object_key = ? ORDER BY owner",
        )
        .bind(&key)
        .fetch_all(&pool)
        .await
        .expect("pin rows");
        assert_eq!(owners, vec!["owner-a".to_string()]);
        let report = sweep(&pool, &cfg).await.expect("sweep");
        assert_eq!(report.deleted_blobs, 0, "owner-a pin still protects");
        assert!(has(&objects, &key));
        clear_cas_pins(&pool, "owner-a", std::slice::from_ref(&key)).await;
        let report = sweep(&pool, &cfg).await.expect("sweep after clear");
        assert_eq!(report.deleted_blobs, 1);
        assert!(!has(&objects, &key));
    }

    /// The per-key Asset recheck reads a pre-308 live deployment's manifest,
    /// not only the snapshot, so an asset the manifest names is not deleted.
    #[tokio::test]
    async fn asset_recheck_reads_pre308_manifest() {
        let (pool, cfg, objects) = test_env().await;
        seed_app(&pool, "app_asset", "void-asset").await;
        seed_target_and_deployment(&pool, "app_asset", "tgt_a", "dep_pre", 1).await;
        let digest = "ef".repeat(16);
        let key = asset_key("app_asset", &digest);
        seed_object(&objects, &key, "asset-body", &old_time());
        sqlx::query(
            "INSERT INTO void_deployment_meta \
             (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
             VALUES ('dep_pre', NULL, 's', '{}', 'd', ?, ?)",
        )
        .bind(serde_json::json!({"/index.html": {"blake3": digest}}).to_string())
        .bind(now_iso())
        .execute(&pool)
        .await
        .expect("meta row");

        let parsed = parse_cas_key(&key);
        let deleted = delete_unreferenced_key(
            &cfg,
            &pool,
            &key,
            &parsed,
            "asset-body".len() as u64,
            Utc::now(),
        )
        .await
        .expect("delete candidate");
        assert!(!deleted, "pre-308 manifest names the asset");
        assert!(has(&objects, &key));
        let report = sweep(&pool, &cfg).await.expect("sweep");
        assert_eq!(report.deleted_blobs, 0);
        assert!(has(&objects, &key));
    }

    /// A batch stop mid-page retries that page (no skipped candidates) and
    /// the published gauges stay at the last completed cycle while a recount
    /// is in progress.
    #[tokio::test]
    async fn page_retry_does_not_skip_and_gauges_keep_last_cycle() {
        let (pool, mut cfg, objects) = test_env().await;
        seed_app(&pool, "app_1", "void-one").await;
        let mut fresh_keys = Vec::new();
        for i in 0..2u8 {
            let digest = format!("{i:02x}").repeat(32);
            let key = worker_key("app_1", &digest);
            seed_object(&objects, &key, "fresh", &fresh_time());
            fresh_keys.push(key);
        }
        let fresh_bytes = 2 * "fresh".len() as i64;
        let mut old_keys = Vec::new();
        for i in 10..16u8 {
            let digest = format!("{i:02x}").repeat(32);
            let key = worker_key("app_1", &digest);
            seed_object(&objects, &key, "blob", &old_time());
            old_keys.push(key);
        }
        // Complete a cycle that deletes the old six and publishes the two
        // fresh survivors as the baseline gauge.
        let report = sweep(&pool, &cfg).await.expect("baseline cycle");
        assert_eq!(report.deleted_blobs, 6);
        assert!(report.cycle_complete);
        let baseline: (i64, i64) =
            sqlx::query_as("SELECT blobs, bytes FROM void_cas_usage WHERE project_id = 'app_1'")
                .fetch_one(&pool)
                .await
                .expect("usage row");
        assert_eq!(baseline, (2, fresh_bytes));

        // Seed a new orphan backlog and drain one deletion per tick; the
        // first tick stops mid-page and the gauges must stay at baseline.
        old_keys.clear();
        for i in 20..24u8 {
            let digest = format!("{i:02x}").repeat(32);
            let key = worker_key("app_1", &digest);
            seed_object(&objects, &key, "blob", &old_time());
            old_keys.push(key);
        }
        cfg.void_cas_gc_batch = 1;
        let report = sweep(&pool, &cfg).await.expect("partial cycle");
        assert_eq!(report.deleted_blobs, 1);
        let during: (i64, i64) =
            sqlx::query_as("SELECT blobs, bytes FROM void_cas_usage WHERE project_id = 'app_1'")
                .fetch_one(&pool)
                .await
                .expect("usage row");
        assert_eq!(during, baseline, "gauges keep the last completed cycle");
        for _ in 0..8 {
            if old_keys.iter().all(|key| !has(&objects, key)) {
                break;
            }
            let report = sweep(&pool, &cfg).await.expect("drain tick");
            assert!(report.deleted_blobs <= 1);
        }
        assert!(
            old_keys.iter().all(|key| !has(&objects, key)),
            "page retry did not skip candidates"
        );
        assert!(fresh_keys.iter().all(|key| has(&objects, key)));
        let final_gauge: (i64, i64) =
            sqlx::query_as("SELECT blobs, bytes FROM void_cas_usage WHERE project_id = 'app_1'")
                .fetch_one(&pool)
                .await
                .expect("usage row");
        assert_eq!(
            final_gauge, baseline,
            "completed cycle republishes fresh survivors"
        );
    }

    /// Orphan pruning removes usage rows of deleted projects while keeping
    /// live ones; old GC hourly counters prune with the hourly metrics.
    #[tokio::test]
    async fn orphan_prune_drops_deleted_project_usage() {
        let (pool, _cfg, _objects) = test_env().await;
        seed_app(&pool, "app_1", "void-one").await;
        let now_s = rfc(Utc::now());
        sqlx::query(
            "INSERT INTO void_cas_usage (project_id, blobs, bytes, updated_at) VALUES \
             ('app_1', 1, 2, ?), ('app_gone', 3, 4, ?)",
        )
        .bind(&now_s)
        .bind(&now_s)
        .execute(&pool)
        .await
        .expect("usage rows");
        prune_orphan_rows(&pool, &now_s).await.expect("prune");
        let usage_projects: Vec<String> =
            sqlx::query_scalar("SELECT project_id FROM void_cas_usage ORDER BY project_id")
                .fetch_all(&pool)
                .await
                .expect("usage projects");
        assert_eq!(usage_projects, vec!["app_1".to_string()]);
    }
}
