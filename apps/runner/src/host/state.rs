//! Runner SQLite held in the bucket (SPEC, Runner state).
//!
//! Goal: losing `runner-data` loses nothing; backups are bucket versioning.
//! Key: `s3://{bucket}/runner/state/noite.sqlite.zst` (+ `noite.sqlite.meta.json`
//! with `{ generation, written_at, codec, sha256, bytes, raw_bytes }`).
//!
//! Write path: a background task holds its own SQLite connection and polls
//! `PRAGMA data_version`, which changes whenever *another* connection
//! commits, so every write counts (the API, deploys, the reconcile loop),
//! not just the API calls someone remembered to mark. Once dirty, it waits
//! 5 s for bursts to settle and uploads at most every 15 s:
//! `VACUUM INTO` a temp file, skip when its hash matches the last upload
//! (T4.3), else zstd-compress (T4.2) and upload, then `meta`. Only the main
//! database is snapshotted — metrics.sqlite is attached, not copied (T4.1).
//! Also on graceful shutdown (2.1). Loss window on a crash: about 22 s of writes.
//!
//! Fencing: the store's conditional writes are not reachable through the aws
//! CLI we ship, so instead each runner claims `runner/state/owner.json` at
//! boot and re-reads it before every upload; a runner that no longer owns the
//! claim stops uploading and says so. The newest runner wins. There is a
//! small race between the read and the upload; it only matters when two
//! installs share one bucket, which is a misconfiguration this surfaces.
//!
//! Boot path: if `NOITE_DB` does not exist, download the snapshot before
//! `db::connect`. A missing snapshot object (the store's own `NoSuchKey`)
//! starts fresh; any other error — a wrong bucket, a proxy 404 page, a
//! transport failure — fails the boot, because starting with an empty
//! database would upload it over the good snapshot on the next write. If
//! both exist, keep the local file.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx::{ConnectOptions, SqlitePool};

use crate::config::Config;
use crate::db;
use crate::host::s3;

const STATE_KEY: &str = "runner/state/noite.sqlite.zst";
const META_KEY: &str = "runner/state/noite.sqlite.meta.json";
const OWNER_KEY: &str = "runner/state/owner.json";
/// Snapshot cadence: poll data_version every 2 s, wait 5 s for bursts to
/// settle, upload at most every 15 s. Worst-case loss on an ungraceful crash
/// is about 22 s of API mutations (2 + 5 + 15); the identical-hash skip
/// below keeps idle installs at zero uploads.
const POLL: Duration = Duration::from_secs(2);
const DEBOUNCE: Duration = Duration::from_secs(5);
const MIN_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, serde::Serialize)]
/// Snapshot health for `/ready` and `make doctor`: whether this runner still
/// owns the bucket claim, how long ago the last upload finished, and the
/// last upload error (cleared by the next success).
pub struct SnapshotStatus {
    pub owner: bool,
    pub last_upload_secs_ago: Option<u64>,
    pub last_error: Option<String>,
}

/// Where the snapshot uploader is. The old encoding was a `dirty` bool plus
/// three loop-local timers, so "the bucket is current", "a write is waiting
/// for the debounce", "an upload is running" and "uploads are off because
/// another runner claimed the bucket" were all indistinguishable from
/// outside — and `/ready` could not tell a current bucket from a stopped
/// uploader.
///
/// ```text
/// stateDiagram-v2
///     Clean --> Dirty: write observed (data_version / mark_dirty)
///     Dirty --> Uploading: debounce + min-interval passed
///     Uploading --> Clean: upload landed (or was identical and skipped)
///     Uploading --> Dirty: error (state retained, retried next pass)
///     Clean --> Suspended: another runner claimed the bucket
///     Dirty --> Suspended: another runner claimed the bucket
///     Uploading --> Suspended: another runner claimed the bucket
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotPhase {
    /// Nothing to upload: the bucket state matches this runner's database.
    Clean,
    /// A write landed; the debounce and min-interval gates decide when.
    Dirty { since: Instant },
    /// An upload is in flight (serialized by `snapshot_lock`). `dirty_during`
    /// records that a write landed while it ran: the upload cannot contain
    /// that write, so the machine goes back to `Dirty` instead of `Clean`.
    Uploading { since: Instant, dirty_during: bool },
    /// Another runner owns the bucket: uploads are off for this process.
    Suspended { reason: String },
}

impl SnapshotPhase {
    /// Whether a write is waiting for the upload gates (the `dirty` bit of
    /// old).
    pub fn is_dirty(&self) -> bool {
        matches!(
            self,
            SnapshotPhase::Dirty { .. }
                | SnapshotPhase::Uploading {
                    dirty_during: true,
                    ..
                }
        )
    }

    /// The first instant this phase's write was noticed, when it has one.
    fn dirty_since(&self) -> Option<Instant> {
        match self {
            SnapshotPhase::Dirty { since } => Some(*since),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct StateSync {
    /// The uploader's lifecycle (see [`SnapshotPhase`]).
    phase: Arc<std::sync::Mutex<SnapshotPhase>>,
    generation: Arc<AtomicU64>,
    /// This runner's claim on the bucket state (see module docs).
    instance: Arc<String>,
    /// False once another runner took the claim; uploads stop.
    owner: Arc<AtomicBool>,
    /// sha256 of the last uploaded snapshot (spec T4.3): an identical
    /// `VACUUM INTO` output skips the upload entirely.
    last_hash: Arc<std::sync::Mutex<Option<String>>>,
    /// Serializes concurrent snapshots (R-08): the sync tick, the admin
    /// endpoint and the shutdown snapshot share one runner and one bucket,
    /// so without this two runs interleave on one temp path and upload
    /// each other's partial bytes. Unique temp names per run (see
    /// `snapshot_tmp_paths`) are the second half of the fix.
    snapshot_lock: Arc<tokio::sync::Mutex<()>>,
    /// When the last upload finished (wall age for `/ready`).
    last_upload: Arc<std::sync::Mutex<Option<Instant>>>,
    /// Last upload failure, cleared by the next success.
    last_error: Arc<std::sync::Mutex<Option<String>>>,
}

impl StateSync {
    pub fn new() -> Self {
        Self {
            phase: Arc::new(std::sync::Mutex::new(SnapshotPhase::Clean)),
            generation: Arc::new(AtomicU64::new(0)),
            instance: Arc::new(uuid::Uuid::new_v4().to_string()),
            owner: Arc::new(AtomicBool::new(true)),
            last_hash: Arc::new(std::sync::Mutex::new(None)),
            snapshot_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_upload: Arc::new(std::sync::Mutex::new(None)),
            last_error: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Mark dirty explicitly (API mutations; the poller catches the rest). A
    /// suspension is terminal for this process: a write cannot un-suspend.
    pub fn mark_dirty(&self) {
        let mut phase = self.lock_phase();
        match &mut *phase {
            SnapshotPhase::Clean => {
                *phase = SnapshotPhase::Dirty {
                    since: Instant::now(),
                }
            }
            // A write cannot un-suspend the uploader, and a write during an
            // upload has to survive it: the snapshot in flight predates it.
            SnapshotPhase::Suspended { .. } => {}
            SnapshotPhase::Uploading { dirty_during, .. } => *dirty_during = true,
            SnapshotPhase::Dirty { .. } => {}
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.lock_phase().is_dirty()
    }

    /// The uploader's current phase (for `/ready` detail and tests).
    pub fn phase(&self) -> SnapshotPhase {
        self.lock_phase().clone()
    }

    fn lock_phase(&self) -> std::sync::MutexGuard<'_, SnapshotPhase> {
        self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether this runner still owns the bucket state (for /ready detail).
    pub fn is_owner(&self) -> bool {
        self.owner.load(Ordering::Relaxed)
    }
    /// Snapshot health for `/ready` (additive: never fails the gate).
    pub fn snapshot_status(&self) -> SnapshotStatus {
        let last_upload_secs_ago = self
            .last_upload
            .lock()
            .ok()
            .and_then(|guard| *guard)
            .map(|at| at.elapsed().as_secs());
        let last_error = self.last_error.lock().ok().and_then(|guard| guard.clone());
        SnapshotStatus {
            owner: self.is_owner(),
            last_upload_secs_ago,
            last_error,
        }
    }

    /// Claim the bucket state for this runner (boot). Continues the stored
    /// generation so it stays monotonic across restarts. R-18: only a missing
    /// meta object counts as "first boot" — a transport error refuses the
    /// boot instead of seeding generation 0, which would defeat the
    /// identical-skip and let the next upload overwrite a good snapshot with
    /// an empty database.
    pub async fn claim(&self, cfg: &Config) -> anyhow::Result<()> {
        match download_text(cfg, META_KEY).await {
            Ok(text) => {
                let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                if let Some(g) = v.get("generation").and_then(serde_json::Value::as_u64) {
                    self.generation.store(g, Ordering::Relaxed);
                }
                // Seed the identical-skip (T4.3) so the first pass after a
                // restart doesn't re-upload an unchanged snapshot.
                if let Some(h) = v.get("sha256").and_then(|x| x.as_str()) {
                    *self.last_hash.lock().unwrap_or_else(|e| e.into_inner()) = Some(h.to_string());
                }
            }
            Err(e) if s3::is_not_found(&e) => {}
            Err(e) => {
                return Err(e.context(format!(
                    "runner state meta download failed for bucket {}; refusing to claim the bucket state",
                    cfg.s3_bucket
                )));
            }
        }
        let claim = serde_json::json!({
            "instance": self.instance.as_str(),
            "claimed_at": chrono::Utc::now().to_rfc3339(),
        });
        upload_text(cfg, OWNER_KEY, &claim.to_string()).await?;
        tracing::info!(instance = %self.instance, "claimed runner state in the bucket");
        Ok(())
    }

    async fn still_owner(&self, cfg: &Config) -> bool {
        let current = download_text(cfg, OWNER_KEY)
            .await
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| {
                v.get("instance")
                    .and_then(|i| i.as_str().map(str::to_owned))
            });
        let mine = match current {
            Some(instance) => instance == *self.instance,
            // Unreadable claim: keep uploading rather than silently stop.
            None => true,
        };
        if !mine && self.owner.swap(false, Ordering::Relaxed) {
            tracing::error!(
                instance = %self.instance,
                "another runner claimed this bucket's state; this runner stops uploading snapshots (two installs share one bucket?)"
            );
        }
        mine
    }

    /// Snapshot now: VACUUM INTO a temp file, upload, update meta. Serialized
    /// by `snapshot_lock`: the sync tick, the admin endpoint and the shutdown
    /// path share this runner, and overlapping runs used to interleave on one
    /// fixed temp path and upload each other's partial bytes (R-08).
    pub async fn snapshot_now(&self, cfg: &Config) -> anyhow::Result<u64> {
        let _snapshot = self.snapshot_lock.lock().await;
        // The latch first: once another runner's claim was seen, this process
        // never uploads again — not even if a later `owner.json` read fails
        // (an unreadable claim used to count as "still mine", which could put
        // a stale database over the newer runner's snapshot).
        if !self.is_owner() || !self.still_owner(cfg).await {
            *self.lock_phase() = SnapshotPhase::Suspended {
                reason: "another runner claimed the bucket state".into(),
            };
            anyhow::bail!("runner state is owned by another runner; not uploading");
        }
        // `Uploading` first: a write that lands while we snapshot marks the
        // phase dirty again and is picked up by the next pass instead of
        // being lost.
        let was = std::mem::replace(
            &mut *self.lock_phase(),
            SnapshotPhase::Uploading {
                since: Instant::now(),
                dirty_during: false,
            },
        );
        let result = self.upload_snapshot(cfg).await;
        match &result {
            // An upload landed: the bucket now holds this state and its meta.
            Ok(bytes) if *bytes > 0 => {
                let now = Instant::now();
                *self.last_upload.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                self.settle_clean(was);
            }
            // Skipped as identical: `last_hash` is only recorded once state
            // and meta both landed, so the bucket already matches. The bucket
            // *is* current, so the upload age restarts here too — otherwise
            // `/ready` reported an ever-growing age for a bucket that was
            // being verified every 15 s.
            Ok(_) => {
                *self.last_upload.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                self.settle_clean(was);
            }
            Err(e) => {
                let msg: String = format!("{e:#}").chars().take(300).collect();
                *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                // Back to dirty, keeping the original write's clock so a
                // failed pass does not restart the debounce.
                *self.lock_phase() = SnapshotPhase::Dirty {
                    since: was.dirty_since().unwrap_or_else(Instant::now),
                };
            }
        }
        result
    }

    /// Land on `Clean`, unless a write arrived during the upload — then the
    /// bucket predates it and the machine stays `Dirty` — or another runner
    /// suspended us mid-flight.
    fn settle_clean(&self, was: SnapshotPhase) {
        let mut phase = self.lock_phase();
        if let SnapshotPhase::Uploading { dirty_during, .. } = *phase {
            *phase = if dirty_during {
                SnapshotPhase::Dirty {
                    since: was.dirty_since().unwrap_or_else(Instant::now),
                }
            } else {
                SnapshotPhase::Clean
            };
        }
    }

    async fn upload_snapshot(&self, cfg: &Config) -> anyhow::Result<u64> {
        let live = db::local_db_path(cfg)
            .unwrap_or_else(|| std::path::PathBuf::from("/data/noite.sqlite"));
        let dir = live.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        // R-08: unique temp names per run — a fixed `.snapshot.sqlite` lets a
        // second concurrent run truncate the first's VACUUM output mid-read.
        // (Runs are also serialized by `snapshot_lock`; the names are defense
        // in depth against any future unlocked caller.)
        let (tmp, src) = snapshot_tmp_paths(&dir);
        let Some(target) = tmp.to_str() else {
            anyhow::bail!("snapshot path is not valid UTF-8");
        };
        // `VACUUM INTO` copies only the main database: metrics.sqlite rides
        // along on the volume but is never snapshotted (spec T4.1). It runs
        // on its own connection: the copy takes seconds on a large database,
        // and the pool's few slots belong to requests. `busy_timeout`
        // matches the pool.
        let mut vacuum = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&live)
            .busy_timeout(std::time::Duration::from_secs(5))
            .connect()
            .await?;
        let sql = format!("VACUUM INTO '{}'", target.replace('\'', "''"));
        if let Err(e) = sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut vacuum)
            .await
        {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.into());
        }
        drop(vacuum);
        // Hashing and compressing a large database is seconds of CPU: off
        // the runtime, or every other task waits for it.
        let packed_path = src.clone();
        let packed = tokio::task::spawn_blocking(move || {
            let packed = compress_snapshot(&tmp, &packed_path);
            let _ = std::fs::remove_file(&tmp);
            if packed.is_err() {
                let _ = std::fs::remove_file(&packed_path);
            }
            packed
        })
        .await??;
        let PackedSnapshot {
            hash,
            raw_len,
            packed_len,
        } = packed;
        // Skip identical snapshots (spec T4.3): writes that don't change
        // bytes upload nothing.
        let unchanged = self
            .last_hash
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .as_deref()
            == Some(hash.as_str());
        if unchanged {
            let _ = tokio::fs::remove_file(&src).await;
            tracing::debug!(hash = %hash, "runner state unchanged; skipping snapshot upload");
            return Ok(0);
        }
        let uploaded = s3::s3_cp_upload(cfg, &src, STATE_KEY).await;
        let _ = tokio::fs::remove_file(&src).await;
        uploaded?;
        crate::telemetry::stats::count_snapshot(packed_len);
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let meta = serde_json::json!({
            "generation": generation,
            "written_at": chrono::Utc::now().to_rfc3339(),
            "codec": "zstd",
            "sha256": hash.as_str(),
            "bytes": packed_len,
            "raw_bytes": raw_len,
            "instance": self.instance.as_str(),
        });
        upload_text(cfg, META_KEY, &serde_json::to_string_pretty(&meta)?).await?;
        // Only now is this hash in the bucket with its meta. Recorded earlier,
        // a failed meta upload would make the retry skip as "identical" and
        // leave stale meta behind, which `claim` seeds the next runner from.
        *self.last_hash.lock().unwrap_or_else(|e| e.into_inner()) = Some(hash);
        tracing::info!(
            bytes = packed_len,
            raw_bytes = raw_len,
            generation,
            "runner state snapshot uploaded"
        );
        Ok(packed_len)
    }
}

/// What [`compress_snapshot`] learned: the raw database's sha256 (hex) and
/// both sizes.
struct PackedSnapshot {
    hash: String,
    raw_len: u64,
    packed_len: u64,
}

/// Hash and zstd-compress (level 3, spec T4.2) `raw` into `packed` in one
/// streaming pass.
fn compress_snapshot(
    raw: &std::path::Path,
    packed: &std::path::Path,
) -> std::io::Result<PackedSnapshot> {
    use sha2::Digest;
    use std::io::{Read, Write};
    let mut input = std::fs::File::open(raw)?;
    let mut encoder = zstd::stream::Encoder::new(std::fs::File::create(packed)?, 3)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut raw_len = 0u64;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        encoder.write_all(&buf[..n])?;
        raw_len += n as u64;
    }
    let packed_len = encoder.finish()?.metadata()?.len();
    Ok(PackedSnapshot {
        hash: hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        raw_len,
        packed_len,
    })
}

/// Unique temp paths for one snapshot run (R-08): the sqlite dump and its
/// zstd packing never share names across runs, so overlapping sync-tick,
/// admin and shutdown snapshots cannot truncate or read each other's bytes.
fn snapshot_tmp_paths(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let tag = uuid::Uuid::new_v4();
    (
        dir.join(format!(".snapshot-{tag}.sqlite")),
        dir.join(format!(".snapshot-{tag}.sqlite.zst")),
    )
}

async fn download_text(cfg: &Config, key: &str) -> anyhow::Result<String> {
    let dest = std::env::temp_dir().join(format!("noite-state-{}", uuid::Uuid::new_v4()));
    let uri = format!("s3://{}/{key}", cfg.s3_bucket);
    let result = s3::s3_cp_download(cfg, &uri, &dest).await;
    let text = tokio::fs::read_to_string(&dest).await;
    let _ = tokio::fs::remove_file(&dest).await;
    result?;
    Ok(text?)
}

async fn upload_text(cfg: &Config, key: &str, text: &str) -> anyhow::Result<()> {
    let src = std::env::temp_dir().join(format!("noite-state-{}", uuid::Uuid::new_v4()));
    tokio::fs::write(&src, text).await?;
    let result = s3::s3_cp_upload(cfg, &src, key).await;
    let _ = tokio::fs::remove_file(&src).await;
    result
}

/// Boot path: if NOITE_DB does not exist, download the snapshot before
/// `db::connect`. Returns Ok(false) only when the bucket has no snapshot; any
/// other failure is an error the caller must not start past (see module
/// docs). Retries a few times first: the store may still be starting.
pub async fn restore_if_missing(cfg: &Config) -> anyhow::Result<bool> {
    let live =
        db::local_db_path(cfg).unwrap_or_else(|| std::path::PathBuf::from("/data/noite.sqlite"));
    if live.exists() {
        return Ok(false);
    }
    if let Some(parent) = live.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    match download_snapshot(cfg, &live).await {
        Ok(restored) => Ok(restored),
        Err(e) => Err(e.context(format!(
            "runner state restore failed for bucket {}; refusing to start with an empty database",
            cfg.s3_bucket
        ))),
    }
}

/// Wait before the next restore attempt: 3 s per attempt number in
/// production (3/6/9/12 s across the five attempts). Tests skip the wait —
/// the attempts still run, only back-to-back — so `restore_if_missing`
/// settles on real loopback I/O with no paused clock: advancing virtual
/// time while sockets are in flight used to starve the stub under load and
/// spuriously expire the requests' own timeouts.
async fn restore_retry_delay(attempt: u64) {
    #[cfg(test)]
    {
        let _ = attempt;
        tokio::task::yield_now().await;
    }
    #[cfg(not(test))]
    tokio::time::sleep(Duration::from_secs(attempt * 3)).await;
}

async fn download_snapshot(cfg: &Config, live: &std::path::Path) -> anyhow::Result<bool> {
    let partial = live.with_extension("sqlite.restoring");
    let mut last_err = None;
    for attempt in 1..=5u64 {
        match try_restore_once(cfg, live, &partial).await {
            Ok(restored) => {
                let _ = tokio::fs::remove_file(&partial).await;
                return Ok(restored);
            }
            Err(e) if s3::is_not_found(&e) => {
                tracing::info!("no runner state snapshot in the bucket; starting fresh");
                return Ok(false);
            }
            Err(e) => {
                tracing::warn!(attempt, error = %e, "runner state restore failed; retrying");
                last_err = Some(e);
                restore_retry_delay(attempt).await;
            }
        }
    }
    let _ = tokio::fs::remove_file(&partial).await;
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("restore failed")))
}

/// One restore attempt. Only a missing key counts as no-snapshot — a
/// transport error must never read as "start fresh".
async fn try_restore_once(
    cfg: &Config,
    live: &std::path::Path,
    partial: &std::path::Path,
) -> anyhow::Result<bool> {
    let uri = format!("s3://{}/{STATE_KEY}", cfg.s3_bucket);
    s3::s3_cp_download(cfg, &uri, partial).await?;
    let packed = tokio::fs::read(partial).await?;
    // The main database is control-plane rows only (metrics live in
    // metrics.sqlite), so a whole-file decode is bounded.
    let raw = zstd::decode_all(&packed[..])?;
    // Rename into place only once complete: a crash mid-write must not leave
    // a truncated database that "exists".
    let decoded = live.with_extension("sqlite.decoded");
    tokio::fs::write(&decoded, raw).await?;
    tokio::fs::rename(&decoded, live).await?;
    tracing::info!(path = %live.display(), "runner state restored from bucket");
    Ok(true)
}

/// Background sync: poll `data_version` on a dedicated connection, then
/// snapshot on the debounce / min-interval schedule from the module docs.
pub fn spawn_sync_task(sync: StateSync, pool: SqlitePool, cfg: Config) {
    tokio::spawn(async move {
        let mut conn = match pool.acquire().await {
            Ok(c) => c.detach(),
            Err(e) => {
                tracing::error!(error = %e, "state sync: no dedicated connection; snapshots disabled");
                return;
            }
        };
        let mut last_version: Option<i64> = None;
        let mut last_upload = Instant::now() - MIN_INTERVAL;
        loop {
            tokio::time::sleep(POLL).await;
            if let Ok(v) = sqlx::query_scalar::<_, i64>("PRAGMA data_version")
                .fetch_one(&mut conn)
                .await
            {
                if last_version.is_some_and(|prev| prev != v) {
                    sync.mark_dirty();
                }
                last_version = Some(v);
            }
            // The phase owns the debounce clock now: `Dirty { since }` is set
            // by whichever write was noticed first, so a pass that is skipped
            // or fails does not restart it.
            let phase = sync.phase();
            let Some(since) = phase.dirty_since() else {
                continue;
            };
            if !should_upload(true, Some(since), last_upload, Instant::now()) {
                continue;
            }
            match sync.snapshot_now(&cfg).await {
                Ok(_) => last_upload = Instant::now(),
                Err(e) => tracing::warn!(error = %e, "state snapshot failed"),
            }
        }
    });
}

/// Pure upload gate (injected clock, no I/O): dirty, quiet for DEBOUNCE, and
/// MIN_INTERVAL since the last upload. Unit-tested with explicit Instants.
fn should_upload(
    dirty: bool,
    dirty_since: Option<Instant>,
    last_upload: Instant,
    now: Instant,
) -> bool {
    dirty
        && dirty_since.is_some_and(|since| now.duration_since(since) >= DEBOUNCE)
        && now.duration_since(last_upload) >= MIN_INTERVAL
}

/// Final snapshot on graceful shutdown (2.1).
pub async fn final_snapshot(sync: &StateSync, cfg: &Config) {
    if let Err(e) = sync.snapshot_now(cfg).await {
        tracing::warn!(error = %e, "final state snapshot failed");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        should_upload, snapshot_tmp_paths, SnapshotPhase, StateSync, DEBOUNCE, MIN_INTERVAL,
    };
    use crate::host::s3::{is_not_found, s3_err_msg};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    /// The uploader's phases: a write is dirty once (its debounce clock is not
    /// restarted by later writes), a landed upload settles clean, a write that
    /// arrived during the upload survives it, and a suspension is terminal.
    #[test]
    fn snapshot_phase_transitions() {
        let sync = StateSync::new();
        assert_eq!(sync.phase(), SnapshotPhase::Clean);
        assert!(!sync.is_dirty());

        sync.mark_dirty();
        let SnapshotPhase::Dirty { since } = sync.phase() else {
            panic!("a write makes it dirty");
        };
        // A later write does not restart the debounce clock (the clock is the
        // first write's instant, so this is exact without waiting).
        sync.mark_dirty();
        assert_eq!(sync.phase(), SnapshotPhase::Dirty { since });

        // An upload takes the phase, and a clean result settles it.
        *sync.lock_phase() = SnapshotPhase::Uploading {
            since,
            dirty_during: false,
        };
        sync.settle_clean(SnapshotPhase::Dirty { since });
        assert_eq!(sync.phase(), SnapshotPhase::Clean);

        // A write during the upload is not lost: `mark_dirty` records it on
        // the in-flight phase, and settling then lands back on `Dirty`.
        sync.mark_dirty();
        let SnapshotPhase::Dirty { since } = sync.phase() else {
            panic!("dirty");
        };
        *sync.lock_phase() = SnapshotPhase::Uploading {
            since,
            dirty_during: false,
        };
        sync.mark_dirty();
        assert!(
            matches!(
                sync.phase(),
                SnapshotPhase::Uploading {
                    dirty_during: true,
                    ..
                }
            ),
            "the write is recorded on the in-flight upload"
        );
        sync.settle_clean(SnapshotPhase::Dirty { since });
        assert!(sync.is_dirty(), "a write during the upload survives it");

        // A suspension is not undone by a write: uploads stay off.
        *sync.lock_phase() = SnapshotPhase::Suspended {
            reason: "another runner".into(),
        };
        sync.mark_dirty();
        assert!(
            matches!(sync.phase(), SnapshotPhase::Suspended { .. }),
            "a suspended uploader never resumes in this process"
        );
    }

    #[test]
    fn only_a_missing_object_counts_as_no_snapshot() {
        let missing = s3_err_msg(
            "download",
            "runner/state/noite.sqlite.zst",
            404,
            "<Code>NoSuchKey</Code>",
        );
        assert!(is_not_found(&missing));
        // A wrong bucket is a configuration error, never "no snapshot" —
        // even when its status is 404.
        let missing_bucket = s3_err_msg(
            "download",
            "runner/state/noite.sqlite.zst",
            404,
            "<Code>NoSuchBucket</Code>",
        );
        assert!(!is_not_found(&missing_bucket));
        let down = anyhow::anyhow!(
            "aws exit 255\nCould not connect to the endpoint URL: \"http://rustfs:9000/noite\""
        );
        assert!(!is_not_found(&down));
    }

    /// R-08: every snapshot run gets its own temp names — two runs never
    /// share a path, so overlapping sync-tick/admin/shutdown snapshots
    /// cannot truncate or read each other's bytes.
    #[test]
    fn snapshot_tmp_paths_are_unique_per_run() {
        let dir = std::path::Path::new("/data");
        let (a_sqlite, a_zst) = snapshot_tmp_paths(dir);
        let (b_sqlite, b_zst) = snapshot_tmp_paths(dir);
        assert_ne!(a_sqlite, b_sqlite);
        assert_ne!(a_zst, b_zst);
        assert_ne!(a_sqlite, a_zst);
        for path in [&a_sqlite, &a_zst, &b_sqlite, &b_zst] {
            assert_eq!(path.parent(), Some(dir));
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            assert!(name.starts_with(".snapshot-"), "{name}");
        }
    }

    /// R-18: `claim` refuses the boot when the meta download fails with a
    /// transport error (it must not seed generation 0 and upload an empty
    /// database over the good snapshot). An unreachable store errors; only
    /// a real 404 counts as first boot. Pointed at a closed port so no
    /// stub is needed — the failure is a certain connection refusal.
    #[tokio::test]
    async fn claim_refuses_boot_on_transport_error() {
        let mut cfg = crate::config::config_for_tests();
        cfg.s3_endpoint = "http://127.0.0.1:1".to_string();
        cfg.s3_public_endpoint = "http://127.0.0.1:1".to_string();
        let sync = super::StateSync::new();
        let err = sync
            .claim(&cfg)
            .await
            .expect_err("claim must fail when the store is unreachable");
        assert!(
            format!("{err:#}").contains("refusing to claim"),
            "unexpected error: {err:#}"
        );
    }

    /// Drive `restore_if_missing` against the stub and return the failure
    /// message. No paused clock: the retry backoff is skipped in tests (see
    /// `restore_retry_delay`), so the five attempts run back-to-back on real
    /// loopback I/O and the future is awaited directly. The 60 s bound is a
    /// pure failure deadline, never a wait.
    /// The boot must refuse (never `Ok(false)`), the error names the bucket,
    /// and no local database is created.
    async fn restore_err_against_missing_body(missing: &[u8], bucket: &str) -> String {
        let dir = std::env::temp_dir().join(format!("noite-state-{}", uuid::Uuid::new_v4()));
        let (endpoint, _store, _refuse) = spawn_state_stub_with_missing(missing).await;
        let mut cfg = crate::config::config_for_tests();
        cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        cfg.s3_endpoint = endpoint.clone();
        cfg.s3_public_endpoint = endpoint;
        cfg.s3_bucket = bucket.to_string();
        let live = crate::db::local_db_path(&cfg).expect("file database");
        assert!(!live.exists(), "nothing restored yet");
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            super::restore_if_missing(&cfg),
        )
        .await
        .expect("restore settles against the stub")
        .expect_err("a misconfigured store must fail the boot, not start fresh");
        let msg = format!("{err:#}");
        assert!(msg.contains(bucket), "the error names the bucket: {msg}");
        assert!(!live.exists(), "no empty database is created");
        std::fs::remove_dir_all(&dir).ok();
        msg
    }

    /// N-2: a wrong bucket answers 404 with a `NoSuchBucket` body. That is a
    /// configuration error, never "no snapshot": the boot is refused instead
    /// of starting with an empty database that the next upload would write
    /// over the good snapshot.
    #[tokio::test]
    async fn restore_refuses_boot_on_missing_bucket() {
        restore_err_against_missing_body(
            b"<?xml version=\"1.0\"?><Error><Code>NoSuchBucket</Code><Message>The specified bucket does not exist</Message></Error>",
            "wrong-bucket",
        )
        .await;
    }

    /// N-2 follow-up: a wrong endpoint path (or proxy / custom domain) answers
    /// GET with a plain 404 HTML page carrying no store code. That is a
    /// misconfiguration too, never "no snapshot": the boot is refused.
    #[tokio::test]
    async fn restore_refuses_boot_on_plain_404_page() {
        restore_err_against_missing_body(
            b"<html><head><title>404 Not Found</title></head><body><h1>Not Found</h1></body></html>",
            "wrong-bucket",
        )
        .await;
    }

    /// Injected-clock gate: nothing uploads before its time, whatever the
    /// wall clock says. Pure function on explicit Instants — no sleeps.
    #[test]
    fn upload_gate_needs_quiet_and_interval() {
        let now = Instant::now();
        let old_upload = now - MIN_INTERVAL;
        // Clean is never uploaded, however stale the last one is.
        assert!(!should_upload(false, None, old_upload, now));
        assert!(!should_upload(false, Some(now - DEBOUNCE), old_upload, now));
        // Dirty but still settling.
        assert!(!should_upload(true, Some(now), old_upload, now));
        // Quiet long enough, but the last upload was just now.
        assert!(!should_upload(true, Some(now - DEBOUNCE), now, now));
        // No first observation yet: the tick is still dating the change.
        assert!(!should_upload(true, None, old_upload, now));
        // Quiet past the debounce and an old enough last upload: go.
        assert!(should_upload(true, Some(now - DEBOUNCE), old_upload, now));
        // Boundaries are inclusive: exactly quiet / exactly due uploads.
        assert!(should_upload(
            true,
            Some(now - DEBOUNCE - std::time::Duration::from_nanos(1)),
            now - MIN_INTERVAL,
            now
        ));
    }

    /// PUTs whose key ends with this suffix get one 403 (a non-retried
    /// refusal), then the hook clears.
    type RefuseOnce = Arc<Mutex<Option<String>>>;

    /// In-test S3 stand-in: PUTs are stored, GETs serve them back, anything
    /// else answers `missing` (a missing key by default). Enough of the store
    /// for `claim` + `snapshot_now` (owner fence, state upload, meta upload)
    /// with no sleeps: the listener is bound before the first client call.
    /// `RefuseOnce` fails one chosen PUT.
    async fn spawn_state_stub() -> (String, Arc<Mutex<HashMap<String, Vec<u8>>>>, RefuseOnce) {
        spawn_state_stub_with_missing(
            b"<?xml version=\"1.0\"?><Error><Code>NoSuchKey</Code></Error>",
        )
        .await
    }

    /// [`spawn_state_stub`] with the missing-key body chosen by the caller: a
    /// `NoSuchBucket` body simulates a wrong bucket name on first boot.
    async fn spawn_state_stub_with_missing(
        missing: &[u8],
    ) -> (String, Arc<Mutex<HashMap<String, Vec<u8>>>>, RefuseOnce) {
        let missing = std::sync::Arc::new(missing.to_vec());
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let store: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let refuse: RefuseOnce = Arc::new(Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind state stub");
        let endpoint = format!("http://{}", listener.local_addr().expect("stub addr"));
        let served = store.clone();
        let refusing = refuse.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let served = served.clone();
                let refusing = refusing.clone();
                let absent = missing.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        let Ok(n) = sock.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        head.extend_from_slice(&buf[..n]);
                        if head.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let head_end = head
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .map(|p| p + 4)
                        .unwrap_or(head.len());
                    let header = String::from_utf8_lossy(&head[..head_end]).into_owned();
                    let mut lines = header.lines();
                    let request = lines.next().unwrap_or_default().to_string();
                    let mut length = 0usize;
                    for line in lines {
                        if let Some(v) = line.strip_prefix("Content-Length:") {
                            length = v.trim().parse().unwrap_or(0);
                        }
                        if let Some(v) = line.strip_prefix("content-length:") {
                            length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = head[head_end..].to_vec();
                    while body.len() < length {
                        let Ok(n) = sock.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&buf[..n]);
                    }
                    let path = request
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .split('?')
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    let refused = request.starts_with("PUT") && {
                        let mut hook = refusing.lock().expect("refuse lock");
                        let hit = hook.as_deref().is_some_and(|suffix| path.ends_with(suffix));
                        if hit {
                            *hook = None;
                        }
                        hit
                    };
                    let (status, payload) = if refused {
                        (
                            "HTTP/1.1 403 Forbidden",
                            b"<?xml version=\"1.0\"?><Error><Code>AccessDenied</Code></Error>"
                                .to_vec(),
                        )
                    } else if request.starts_with("PUT") {
                        served.lock().expect("store lock").insert(path, body);
                        ("HTTP/1.1 200 OK", Vec::new())
                    } else {
                        match served.lock().expect("store lock").get(&path).cloned() {
                            Some(found) => ("HTTP/1.1 200 OK", found),
                            None => ("HTTP/1.1 404 Not Found", (*absent).clone()),
                        }
                    };
                    let _ = sock
                        .write_all(
                            format!(
                                "{status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                    let _ = sock.write_all(&payload).await;
                });
            }
        });
        (endpoint, store, refuse)
    }

    /// End to end against the stub: claim, upload, identical-skip, status —
    /// the phases a lane kill test would observe, at unit-test speed.
    #[tokio::test]
    async fn snapshot_uploads_and_reports_status() {
        let dir = std::env::temp_dir().join(format!("noite-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let (endpoint, store, _refuse) = spawn_state_stub().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        cfg.s3_endpoint = endpoint.clone();
        cfg.s3_public_endpoint = endpoint;
        let pool = crate::db::connect(&cfg.database_url)
            .await
            .expect("test database");
        sqlx::query("INSERT INTO app (id, slug, name, status, subdomain, git_prefix, fleet_bucket, created_at, updated_at) VALUES ('a1', 'shop', 'Shop', 'running', 'shop.x', 'git/shop/', 'fleets/shop/', 't', 't')")
            .execute(&pool)
            .await
            .expect("seed app");
        let sync = super::StateSync::new();
        sync.claim(&cfg).await.expect("claim against stub");
        let bytes = sync.snapshot_now(&cfg).await.expect("snapshot");
        assert!(bytes > 0, "a seeded database uploads bytes");
        let status = sync.snapshot_status();
        assert!(status.owner, "stub answers the fence with our claim");
        assert!(status.last_upload_secs_ago.is_some());
        assert!(status.last_error.is_none());
        // Unchanged bytes upload nothing (T4.3 identical-skip).
        let skipped = sync.snapshot_now(&cfg).await.expect("resnapshot");
        assert_eq!(skipped, 0);
        // The meta object carries generation 1 with this run's hash.
        let meta_key = store
            .lock()
            .expect("store lock")
            .keys()
            .find(|k| k.ends_with("runner/state/noite.sqlite.meta.json"))
            .cloned()
            .expect("meta uploaded");
        let meta: serde_json::Value =
            serde_json::from_slice(&store.lock().expect("store lock")[&meta_key])
                .expect("meta is JSON");
        assert_eq!(meta["generation"], 1);
        assert!(meta["sha256"].as_str().is_some_and(|h| !h.is_empty()));
        // The `/ready` + doctor contract: these exact keys.
        let body = serde_json::to_value(sync.snapshot_status()).expect("status JSON");
        assert!(body.get("owner").is_some());
        assert!(body.get("last_upload_secs_ago").is_some());
        assert!(body.get("last_error").is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A meta upload that fails after the state object landed must not let
    /// the retry skip as "identical": the retry re-uploads state and meta, so
    /// the bucket's meta (which `claim` seeds the next runner from) matches
    /// the state, and `/ready` reports the failure until then.
    #[tokio::test]
    async fn a_failed_meta_upload_is_retried_not_skipped() {
        let dir = std::env::temp_dir().join(format!("noite-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let (endpoint, store, refuse) = spawn_state_stub().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        cfg.s3_endpoint = endpoint.clone();
        cfg.s3_public_endpoint = endpoint;
        let pool = crate::db::connect(&cfg.database_url)
            .await
            .expect("test database");
        sqlx::query("INSERT INTO app (id, slug, name, status, subdomain, git_prefix, fleet_bucket, created_at, updated_at) VALUES ('a1', 'shop', 'Shop', 'running', 'shop.x', 'git/shop/', 'fleets/shop/', 't', 't')")
            .execute(&pool)
            .await
            .expect("seed app");
        let sync = super::StateSync::new();
        sync.claim(&cfg).await.expect("claim against stub");

        *refuse.lock().expect("refuse lock") = Some(super::META_KEY.to_string());
        sync.snapshot_now(&cfg)
            .await
            .expect_err("the refused meta PUT fails the snapshot");
        let failed = sync.snapshot_status();
        assert!(failed.last_error.is_some(), "the failure is reported");
        assert!(
            failed.last_upload_secs_ago.is_none(),
            "nothing fully landed"
        );

        // Same database bytes: the retry must upload again, not skip.
        let bytes = sync.snapshot_now(&cfg).await.expect("retry");
        assert!(
            bytes > 0,
            "the retry re-uploads instead of skipping as identical"
        );
        let healed = sync.snapshot_status();
        assert!(healed.last_error.is_none());
        assert!(healed.last_upload_secs_ago.is_some());
        let meta_raw = store
            .lock()
            .expect("store lock")
            .iter()
            .find(|(k, _)| k.ends_with(super::META_KEY))
            .map(|(_, v)| v.clone())
            .expect("meta uploaded on the retry");
        let meta: serde_json::Value = serde_json::from_slice(&meta_raw).expect("meta is JSON");
        assert!(meta["sha256"].as_str().is_some_and(|h| !h.is_empty()));

        // Now the skip is honest: unchanged bytes upload nothing and keep
        // the real upload age.
        assert_eq!(sync.snapshot_now(&cfg).await.expect("skip"), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Restore parity: what the snapshot uploads decodes to the live rows —
    /// the meta hash matches the dump, `integrity_check` passes, and every
    /// table's row count matches. A write after the snapshot is picked up by
    /// the next pass (the hash moves, so nothing skips) and the dump then
    /// carries the new row.
    #[tokio::test]
    async fn snapshot_restores_live_rows_and_picks_up_writes() {
        let dir = std::env::temp_dir().join(format!("noite-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let (endpoint, store, _refuse) = spawn_state_stub().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        cfg.s3_endpoint = endpoint.clone();
        cfg.s3_public_endpoint = endpoint;
        let pool = crate::db::connect(&cfg.database_url)
            .await
            .expect("test database");
        sqlx::query("INSERT INTO principal (id, kind, display, created_at) VALUES ('op-1', 'operator', 'o', 't')")
            .execute(&pool)
            .await
            .expect("seed principal");
        sqlx::query(
            "INSERT INTO `grant` (id, principal_id, label, token_digest, scopes, resource_type, created_at)              VALUES ('g-1', 'op-1', 'l', 'aa', '[\"project:read\"]', 'instance', 't')",
        )
        .execute(&pool)
        .await
        .expect("seed grant");
        sqlx::query(
            "INSERT INTO audit_log (ts, actor_id, grant_id, action, scopes, outcome)              VALUES ('t', 'op-1', 'g-1', 'grant.mint', '[\"project:read\"]', 'ok')",
        )
        .execute(&pool)
        .await
        .expect("seed audit");
        let sync = super::StateSync::new();
        sync.claim(&cfg).await.expect("claim against stub");
        let bytes = sync.snapshot_now(&cfg).await.expect("snapshot");
        assert!(bytes > 0);

        let dumped = restore_snapshot_dump(&store, &dir, "first").await;
        assert_eq!(row_counts(&dumped).await, (1, 1, 1));

        sqlx::query(
            "INSERT INTO audit_log (ts, actor_id, grant_id, action, scopes, outcome)              VALUES ('t2', 'op-1', 'g-1', 'usage.read', '[]', 'ok')",
        )
        .execute(&pool)
        .await
        .expect("second write");
        // The change must not skip: the next pass uploads again and the new
        // dump carries the new row.
        let bytes = sync.snapshot_now(&cfg).await.expect("resnapshot");
        assert!(bytes > 0, "a write after the snapshot uploads again");
        let dumped = restore_snapshot_dump(&store, &dir, "second").await;
        assert_eq!(row_counts(&dumped).await, (1, 1, 2));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `(principals, grants, audit rows)` in a decoded snapshot dump.
    async fn row_counts(dumped: &std::path::Path) -> (i64, i64, i64) {
        // Raw pool: `db::connect` would apply the schema (writes) and
        // refuse the read-only file.
        let url = format!("sqlite:{}?mode=ro", dumped.display());
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("open dump");
        let principals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principal")
            .fetch_one(&pool)
            .await
            .expect("count principals");
        let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM main.`grant`")
            .fetch_one(&pool)
            .await
            .expect("count grants");
        let audit: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
            .fetch_one(&pool)
            .await
            .expect("count audit");
        // `connect` refuses a corrupt file before any query runs; the
        // explicit check pins the restore contract anyway.
        let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&pool)
            .await
            .expect("integrity check");
        assert_eq!(integrity, "ok");
        (principals, grants, audit)
    }

    /// Decode the stub's stored snapshot object to `dir` (`name` tag) and
    /// check it against the stored meta hash. Returns the dump path.
    async fn restore_snapshot_dump(
        store: &Mutex<HashMap<String, Vec<u8>>>,
        dir: &std::path::Path,
        name: &str,
    ) -> std::path::PathBuf {
        let guard = store.lock().expect("store lock");
        let packed = guard
            .values()
            .find(|v| v.len() > 16 && v[0] == 0x28 && v[1] == 0xB5)
            .expect("a zstd snapshot object was uploaded")
            .clone();
        let meta_raw = guard
            .iter()
            .find(|(k, _)| k.ends_with(super::META_KEY))
            .map(|(_, v)| v.clone())
            .expect("meta uploaded");
        drop(guard);
        let meta: serde_json::Value = serde_json::from_slice(&meta_raw).expect("meta is JSON");
        assert_eq!(meta["codec"], "zstd");
        let raw = zstd::decode_all(&packed[..]).expect("snapshot decodes");
        assert_eq!(
            meta["raw_bytes"].as_u64(),
            Some(raw.len() as u64),
            "meta raw_bytes matches the dump"
        );
        let digest: String = {
            use sha2::Digest;
            let mut h = sha2::Sha256::new();
            h.update(&raw);
            h.finalize().iter().map(|b| format!("{b:02x}")).collect()
        };
        assert_eq!(
            meta["sha256"].as_str(),
            Some(digest.as_str()),
            "meta sha256 matches the dump"
        );
        let dumped = dir.join(format!("restored-{name}.sqlite"));
        std::fs::write(&dumped, &raw).expect("write dump");
        dumped
    }

    /// A failed upload records the error for `/ready` and stays dirty, so
    /// the next tick retries instead of dropping the change.
    #[tokio::test]
    async fn snapshot_failure_records_status_and_stays_dirty() {
        let dir = std::env::temp_dir().join(format!("noite-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut cfg = crate::config::config_for_tests();
        cfg.database_url = format!("sqlite:{}?mode=rwc", dir.join("noite.sqlite").display());
        cfg.s3_endpoint = "http://127.0.0.1:1".to_string();
        cfg.s3_public_endpoint = "http://127.0.0.1:1".to_string();
        let sync = super::StateSync::new();
        sync.mark_dirty();
        sync.snapshot_now(&cfg)
            .await
            .expect_err("closed-port store must fail the upload");
        assert!(
            sync.is_dirty(),
            "a failed upload stays dirty for the next tick"
        );
        let status = sync.snapshot_status();
        assert!(status.last_upload_secs_ago.is_none());
        assert!(
            status.last_error.is_some_and(|e| !e.is_empty()),
            "the failure is reported, not swallowed"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
