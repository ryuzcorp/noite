//! Per-project storage byte gauges (stack spec §4.7): `durable_bytes` and
//! `r2_bytes` for the current hour, served by `GET /api/v1/usage`.
//!
//! A bounded background tick walks one S3 prefix per project (`r2/` objects
//! are R2 bytes, everything else under the fleet prefix is D1 durability
//! plus co-located engine state) and stores one complete project sample.
//! The feed serves that sample from the database; it never lists the bucket
//! on a request, so a page stays far under the request deadline no matter
//! how many projects or keys the install holds.
//!
//! Contract:
//! - **Unknown, never zero.** A complete walk over an empty prefix stores
//!   an explicit zero. Any failure (unreachable bucket, a timed-out LIST,
//!   malformed fleet bucket) or a truncated walk (past the page cap) stores
//!   nothing: the previous complete row stays until a newer complete one
//!   lands, and a project with no stored row is absent from the feed.
//!   A partial sum must never read as an exact one downstream.
//! - **A sample belongs to the hour it was walked.** The row's `window` is
//!   the walk's UTC hour and the feed serves a row only while that hour is
//!   still current — the gauge re-emits while its hour is current and goes
//!   absent at rollover until the next tick samples the new hour. `window`
//!   and `sampledAt` name the last complete sample.
//! - **No locks across I/O.** The SQLite write is one short upsert after all
//!   LISTs for the project finish. No transaction spans a listing.
//! - **Bounded.** At most [`MAX_PROJECTS_PER_TICK`] least-recently-attempted
//!   (stale hours first) projects per tick, at most
//!   [`MAX_CONCURRENT_WALKS`] walks in flight, a [`TICK_BUDGET`]
//!   wall-clock budget every walk ends at, and [`LIST_TIMEOUT`] per LIST. A
//!   slow or failing prefix occupies one slot for at most the tick budget
//!   and can never starve the others: an attempt advances a durable
//!   round-robin key even on failure, and a project cut off mid-walk is
//!   omitted, never published partially.
//!
//! Sampling uses the same scoped store credentials as the deploy/data plane;
//! the durable row carries only numbers, never credentials or key names.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use crate::config::Config;
use crate::db;
use crate::host::s3;
use crate::models::{now_iso, App};

/// First sample after boot (fleets are still starting before this).
const FIRST_SAMPLE_DELAY: Duration = Duration::from_secs(120);
/// Steady-state cadence between the end of one tick and the start of the
/// next. The gauge re-emits from the database while its hour is current, so
/// a ten-minute cadence keeps every hour freshly sampled.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(600);
/// A project whose attempt failed is retried after twice the cadence, so a
/// permanently failing project rotates behind every project that can still
/// be walked.
const FAILED_ATTEMPT_BACKOFF: Duration = Duration::from_secs(1200);
/// Projects walked per tick (least recently attempted first).
const MAX_PROJECTS_PER_TICK: usize = 8;
/// Prefix walks in flight at once: enough to overlap a remote store's round
/// trips, few enough to bound its load. A slow project occupies one slot;
/// the others keep rotating through the remaining candidates.
const MAX_CONCURRENT_WALKS: usize = 4;
/// S3 LIST pages per project walk: 100 pages of 1000 keys. Past the cap the
/// walk is truncated and the project is omitted (a partial sum must never
/// read as an exact total).
const STORAGE_MAX_PAGES: usize = 100;
const STORAGE_PAGE_KEYS: usize = 1000;
/// Wall-clock budget for one tick. Every walk ends at this deadline, so one
/// slow prefix can hold a slot but never extend the tick past one LIST
/// timeout; stale hours sort first, so the post-rollover refresh is prompt.
const TICK_BUDGET: Duration = Duration::from_secs(10 * 60);
/// One S3 LIST: the native call already carries its own 20 s transport
/// timeout; this is the per-request budget above it, clamped by the walk's
/// remaining tick budget.
const LIST_TIMEOUT: Duration = Duration::from_secs(25);

/// One complete project sample, ready for the store: both gauges from the
/// same walk, so the two kinds never disagree about the bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSample {
    pub r2_bytes: i64,
    pub durable_bytes: i64,
    pub sampled_at: String,
    pub window: String,
}

/// A stored gauge row, as `GET /api/v1/usage` reads it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StoredGauge {
    pub app_id: String,
    pub r2_bytes: i64,
    pub durable_bytes: i64,
    pub window: String,
    pub sampled_at: String,
}

/// Counts for the tick log. Deliberately carries no error text or
/// credentials: names, numbers and outcomes only.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    pub considered: usize,
    pub sampled: usize,
    pub omitted: usize,
    pub pages: usize,
}

impl TickReport {
    pub fn noteworthy(&self) -> bool {
        self.sampled > 0 || self.omitted > 0
    }
}

/// Current UTC hour (`…T07:00:00Z`), the window of every stored sample.
pub fn current_hour() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:00:00Z").to_string()
}

/// `s3://bucket/prefix` → `(bucket, prefix)`. Relative or malformed fleet
/// buckets (tests, dev) walk nothing instead of mismeasuring.
pub(crate) fn split_bucket_uri(uri: &str) -> Option<(String, String)> {
    let rest = uri.strip_prefix("s3://")?;
    let (bucket, prefix) = match rest.split_once('/') {
        Some((bucket, prefix)) => (bucket, prefix),
        None => (rest, ""),
    };
    if bucket.is_empty() || prefix.is_empty() {
        return None;
    }
    Some((bucket.to_string(), format!("{prefix}/").replace("//", "/")))
}

/// One bounded prefix walk. `(r2_bytes, durable_bytes)` for the project, or
/// `None` when the prefix cannot be listed exactly (truncated past the page
/// cap, unreachable bucket, lapsed project deadline): the caller omits the
/// project rather than guessing. `pages` counts the LISTs the walk issued.
async fn measure(
    cfg: &Config,
    bucket: &str,
    prefix: &str,
    deadline: Instant,
) -> (Option<(i64, i64)>, usize) {
    let mut r2_bytes: u64 = 0;
    let mut other_bytes: u64 = 0;
    let mut continuation: Option<String> = None;
    let mut pages = 0;
    for _ in 0..STORAGE_MAX_PAGES {
        if Instant::now() >= deadline {
            return (None, pages);
        }
        // The remaining tick budget bounds every LIST: a hung store omits
        // the project instead of stalling the tick.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let listed = tokio::time::timeout(
            LIST_TIMEOUT.min(remaining.max(Duration::from_millis(1))),
            s3::s3_list_page(
                cfg,
                bucket,
                prefix,
                None,
                STORAGE_PAGE_KEYS,
                continuation.as_deref(),
            ),
        )
        .await;
        let page = match listed {
            Ok(Ok(page)) => page,
            Ok(Err(e)) => {
                tracing::warn!(error = %format!("{e:#}"), "storage gauge list failed; omitting");
                return (None, pages);
            }
            Err(_) => {
                tracing::warn!("storage gauge list timed out; omitting");
                return (None, pages);
            }
        };
        pages += 1;
        for object in &page.objects {
            if object
                .key
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with("r2/"))
            {
                r2_bytes += object.size;
            } else {
                other_bytes += object.size;
            }
        }
        continuation = page.next;
        if continuation.is_none() {
            return (
                Some((
                    r2_bytes.min(i64::MAX as u64) as i64,
                    other_bytes.min(i64::MAX as u64) as i64,
                )),
                pages,
            );
        }
    }
    tracing::warn!("storage gauge truncated past the page cap; omitting");
    (None, pages)
}

/// Store one complete sample. One upsert, no surrounding transaction: the
/// feed either sees the previous complete row or this one.
async fn store(pool: &SqlitePool, sample: &ProjectSample, app_id: &str) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO storage_usage \
         (app_id, r2_bytes, durable_bytes, window, sampled_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET \
         r2_bytes = excluded.r2_bytes, \
         durable_bytes = excluded.durable_bytes, \
         window = excluded.window, \
         sampled_at = excluded.sampled_at",
    )
    .bind(app_id)
    .bind(sample.r2_bytes)
    .bind(sample.durable_bytes)
    .bind(&sample.window)
    .bind(&sample.sampled_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// The durable round-robin key per project: when its next attempt is due.
/// Written for every attempt, success or failure, so a project that never
/// completes still moves behind the others.
async fn attempt_keys(pool: &SqlitePool) -> HashMap<String, String> {
    match sqlx::query_as::<_, (String, String)>(
        "SELECT app_id, next_attempt_at FROM storage_usage_attempt",
    )
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows.into_iter().collect(),
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "storage usage attempt-key read failed");
            HashMap::new()
        }
    }
}

async fn note_attempt(pool: &SqlitePool, app_id: &str, success: bool) {
    let delay = if success {
        SAMPLE_INTERVAL
    } else {
        FAILED_ATTEMPT_BACKOFF
    };
    let next = (chrono::Utc::now() + chrono::Duration::from_std(delay).unwrap_or_default())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    if let Err(error) = sqlx::query(
        "INSERT INTO storage_usage_attempt (app_id, next_attempt_at) VALUES (?, ?) \
         ON CONFLICT(app_id) DO UPDATE SET next_attempt_at = excluded.next_attempt_at",
    )
    .bind(app_id)
    .bind(next)
    .execute(pool)
    .await
    {
        tracing::warn!(app = %app_id, error = %format!("{error:#}"), "storage usage attempt-key write failed");
    }
}

/// One walk's outcome, aggregated into the tick report after every walk
/// settles: skipped walks started past the tick deadline and never touched
/// the store, so they count toward nothing.
struct WalkOutcome {
    attempted: bool,
    sampled: bool,
    pages: usize,
}

/// One bounded measurement pass. Least-recently-attempted projects go first,
/// so a fleet larger than [`MAX_PROJECTS_PER_TICK`] still rotates; at most
/// [`MAX_CONCURRENT_WALKS`] walks are in flight, every walk ends at the tick
/// deadline, and an attempt key advances even on failure — so one slow or
/// failing prefix occupies a single slot for at most the tick budget and can
/// never starve the others or extend the tick past one LIST timeout.
pub async fn sample_tick(pool: &SqlitePool, cfg: &Config) -> TickReport {
    let deadline = Instant::now() + TICK_BUDGET;
    let apps = match db::list_apps(pool).await {
        Ok(apps) => apps,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "storage usage app read failed");
            return TickReport::default();
        }
    };
    // Only real fleet prefixes are walkable; anything else is unknown and
    // never sampled (and never stored as a zero).
    let mut candidates: Vec<(App, String, String)> = apps
        .into_iter()
        .filter_map(|app| {
            let (bucket, prefix) = split_bucket_uri(&app.fleet_bucket)?;
            Some((app, bucket, prefix))
        })
        .collect();
    let attempts = attempt_keys(pool).await;
    // A sample belongs to the hour it was walked: rows from a past hour (or
    // no row at all) read as absent until the new hour is walked, so stale
    // projects sort ahead of fresh ones and the first tick after a rollover
    // refreshes the stalest gauges first.
    let hour = current_hour();
    let windows: HashMap<String, String> =
        match sqlx::query_as::<_, (String, String)>("SELECT app_id, window FROM storage_usage")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => rows.into_iter().collect(),
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "storage usage window read failed");
                HashMap::new()
            }
        };
    candidates.sort_by(|(a, _, _), (b, _, _)| {
        let a_fresh = windows.get(&a.id).is_some_and(|w| w == &hour);
        let b_fresh = windows.get(&b.id).is_some_and(|w| w == &hour);
        (
            a_fresh,
            attempts.get(&a.id).map(String::as_str).unwrap_or(""),
            &a.id,
        )
            .cmp(&(
                b_fresh,
                attempts.get(&b.id).map(String::as_str).unwrap_or(""),
                &b.id,
            ))
    });
    let selected: Vec<(App, String, String)> =
        candidates.into_iter().take(MAX_PROJECTS_PER_TICK).collect();
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_WALKS));
    let walks = selected.into_iter().map(|(app, bucket, prefix)| {
        let semaphore = semaphore.clone();
        async move {
            let _permit = semaphore.acquire_owned().await.expect("walk semaphore");
            if Instant::now() >= deadline {
                return WalkOutcome {
                    attempted: false,
                    sampled: false,
                    pages: 0,
                };
            }
            let (measured, pages) = measure(cfg, &bucket, &prefix, deadline).await;
            let success = match measured {
                Some((r2_bytes, durable_bytes)) => {
                    let sample = ProjectSample {
                        r2_bytes,
                        durable_bytes,
                        sampled_at: now_iso(),
                        window: current_hour(),
                    };
                    match store(pool, &sample, &app.id).await {
                        Ok(()) => true,
                        Err(error) => {
                            tracing::warn!(project = %app.slug, error = %format!("{error:#}"), "storage usage store failed");
                            false
                        }
                    }
                }
                None => false,
            };
            note_attempt(pool, &app.id, success).await;
            WalkOutcome {
                attempted: true,
                sampled: success,
                pages,
            }
        }
    });
    let mut report = TickReport::default();
    for outcome in futures::future::join_all(walks).await {
        if !outcome.attempted {
            continue;
        }
        report.considered += 1;
        report.pages += outcome.pages;
        if outcome.sampled {
            report.sampled += 1;
        } else {
            report.omitted += 1;
        }
    }
    report
}

/// The stored gauge for one project, or every project. Feed-only read; a
/// failed read serves no storage records (unknown), never zero.
pub async fn stored_gauges(pool: &SqlitePool, app_id: Option<&str>) -> Vec<StoredGauge> {
    let result = match app_id {
        Some(id) => {
            sqlx::query_as::<_, StoredGauge>(
                "SELECT app_id, r2_bytes, durable_bytes, window, sampled_at \
                 FROM storage_usage WHERE app_id = ?",
            )
            .bind(id)
            .fetch_all(pool)
            .await
        }
        None => {
            sqlx::query_as::<_, StoredGauge>(
                "SELECT app_id, r2_bytes, durable_bytes, window, sampled_at \
                 FROM storage_usage",
            )
            .fetch_all(pool)
            .await
        }
    };
    match result {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "storage usage gauge read failed");
            Vec::new()
        }
    }
}

/// Background cadence: first sample after fleets have settled, then every
/// [`SAMPLE_INTERVAL`]. Exits with the process (like the other schedulers).
pub async fn run_scheduler(pool: SqlitePool, cfg: std::sync::Arc<Config>) {
    tokio::time::sleep(FIRST_SAMPLE_DELAY).await;
    loop {
        let report = sample_tick(&pool, &cfg).await;
        if report.noteworthy() {
            tracing::info!(
                considered = report.considered,
                sampled = report.sampled,
                omitted = report.omitted,
                pages = report.pages,
                "sampled storage usage"
            );
        }
        tokio::time::sleep(SAMPLE_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_uri_splits() {
        assert_eq!(
            split_bucket_uri("s3://noite/fleets/shop"),
            Some(("noite".to_string(), "fleets/shop/".to_string()))
        );
        assert!(split_bucket_uri("fleets/shop").is_none());
        assert!(split_bucket_uri("s3://noite").is_none());
    }
}
