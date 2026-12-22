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
//!   malformed fleet bucket) or a walk cut off by its deadline stores
//!   nothing: the previous complete row stays until a newer complete one
//!   lands, and a project with no stored row is absent from the feed.
//!   A partial sum must never read as an exact one downstream. A walk that
//!   still cannot finish is warned by app id, so an unmeasurable project is
//!   visible instead of silently absent.
//! - **A sample belongs to the hour its walk started.** The row's `window`
//!   is the walk-start UTC hour and the feed serves a row only while that
//!   hour is still current — the gauge re-emits while its hour is current
//!   and goes absent at rollover until the next tick samples the new hour.
//!   A walk that crosses the hour boundary is still attributed to its start
//!   hour, so it may serve briefly or arrive already stale (absent until
//!   the next tick); `window` and `sampledAt` always name the last complete
//!   walk.
//! - **No locks across I/O.** The SQLite write is one short upsert after all
//!   LISTs for the project finish. No transaction spans a listing.
//! - **Bounded.** Every tick walks every project with no sample for the
//!   current hour (least-recently-attempted first; already-sampled projects
//!   are skipped, so each is walked about once per hour), at most
//!   [`MAX_CONCURRENT_WALKS`] walks in flight, every walk ending at its own
//!   [`WALK_BUDGET`] deadline (and the tick at [`TICK_BUDGET`]), with
//!   [`LIST_TIMEOUT`] per LIST. There is no page cap: the deadline is the
//!   bound, so arbitrarily large prefixes are measured. A slow, huge or
//!   failing prefix occupies one slot for at most its walk budget and can
//!   never starve the others: an attempt advances a durable round-robin key
//!   (with backoff on failure) even on failure, and a project cut off
//!   mid-walk is omitted, never published partially.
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
/// next. An all-fresh tick costs only two database reads, so a short
/// cadence keeps the post-rollover refresh prompt without store load.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(180);
/// A project whose attempt failed is not retried until this much later, so
/// a permanently failing project does not burn a walk slot every tick.
const FAILED_ATTEMPT_BACKOFF: Duration = Duration::from_secs(1200);
/// Prefix walks in flight at once: enough to overlap a remote store's round
/// trips, few enough to bound its load. A slow project occupies one slot;
/// the others keep rotating through the remaining candidates.
const MAX_CONCURRENT_WALKS: usize = 4;
/// Keys per S3 LIST page. There is deliberately no page cap: the walk
/// deadline is the bound, so arbitrarily large prefixes are measured.
const STORAGE_PAGE_KEYS: usize = 1000;
/// Wall-clock budget for one tick: an outer bound the whole pass ends at.
/// Stale hours sort first, so the post-rollover refresh is prompt.
const TICK_BUDGET: Duration = Duration::from_secs(10 * 60);
/// Wall-clock budget for one walk, counted from the moment it leaves the
/// concurrency queue. One huge or hung project holds a slot for at most
/// this long per tick — never the whole tick, tick after tick — and is
/// warned by app id when it cannot finish.
const WALK_BUDGET: Duration = Duration::from_secs(5 * 60);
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

/// Tick budgets, so tests can shrink the wall-clock bounds without
/// changing production cadence.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TickBudgets {
    pub(crate) tick: Duration,
    pub(crate) walk: Duration,
}

impl Default for TickBudgets {
    fn default() -> Self {
        Self {
            tick: TICK_BUDGET,
            walk: WALK_BUDGET,
        }
    }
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
/// `None` when the prefix cannot be listed exactly (unreachable bucket, a
/// LIST that errors or times out, or the lapsed walk deadline): the caller
/// omits the project rather than guessing. There is no page cap — the walk
/// deadline is the bound — so a partial sum never reads as an exact total.
/// `pages` counts the LISTs the walk issued.
async fn measure(
    cfg: &Config,
    app: &App,
    bucket: &str,
    prefix: &str,
    deadline: Instant,
) -> (Option<(i64, i64)>, usize) {
    let mut r2_bytes: u64 = 0;
    let mut other_bytes: u64 = 0;
    let mut continuation: Option<String> = None;
    let mut pages = 0;
    loop {
        if Instant::now() >= deadline {
            tracing::warn!(project = %app.id, slug = %app.slug, pages, "storage gauge walk cut off by its deadline; omitting");
            return (None, pages);
        }
        // The remaining walk budget bounds every LIST: a hung store omits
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
                tracing::warn!(project = %app.id, slug = %app.slug, pages, error = %format!("{e:#}"), "storage gauge list failed; omitting");
                return (None, pages);
            }
            Err(_) => {
                tracing::warn!(project = %app.id, slug = %app.slug, pages, "storage gauge list timed out; omitting");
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
/// A success key marks the attempt time (ordering only — the fresh sample
/// itself gates re-walks); a failure key carries the backoff, and the tick
/// skips the project until it lapses.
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
    let next = if success {
        chrono::Utc::now()
    } else {
        chrono::Utc::now() + chrono::Duration::from_std(FAILED_ATTEMPT_BACKOFF).unwrap_or_default()
    }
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

/// One bounded measurement pass with production budgets.
pub async fn sample_tick(pool: &SqlitePool, cfg: &Config) -> TickReport {
    sample_tick_with(pool, cfg, &TickBudgets::default()).await
}

/// One bounded measurement pass. Every project with no sample for the
/// current hour is walked, least-recently-attempted first; already-sampled
/// projects are skipped (about one walk per project per hour), and so is a
/// project whose failure backoff has not lapsed. At most
/// [`MAX_CONCURRENT_WALKS`] walks are in flight, every walk ends at its own
/// walk deadline (and the tick at the tick deadline), and an attempt key
/// advances even on failure — so one slow, huge or failing prefix occupies
/// a single slot for at most its walk budget and can never starve the
/// others or extend the tick past one LIST timeout. An all-fresh tick walks
/// nothing and costs only the two reads that prove it.
pub(crate) async fn sample_tick_with(
    pool: &SqlitePool,
    cfg: &Config,
    budgets: &TickBudgets,
) -> TickReport {
    let tick_start = Instant::now();
    let tick_deadline = tick_start + budgets.tick;
    let apps = match db::list_apps(pool).await {
        Ok(apps) => apps,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "storage usage app read failed");
            return TickReport::default();
        }
    };
    // Only real fleet prefixes are walkable; anything else is unknown and
    // never sampled (and never stored as a zero).
    let candidates: Vec<(App, String, String)> = apps
        .into_iter()
        .filter_map(|app| {
            let (bucket, prefix) = split_bucket_uri(&app.fleet_bucket)?;
            Some((app, bucket, prefix))
        })
        .collect();
    // A sample belongs to the hour its walk started: rows from a past hour
    // (or no row at all) read as absent until the new hour is walked.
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
    let mut stale: Vec<(App, String, String)> = candidates
        .into_iter()
        .filter(|(app, _, _)| !windows.get(&app.id).is_some_and(|w| w == &hour))
        .collect();
    if stale.is_empty() {
        return TickReport::default();
    }
    // A failed attempt backs off: a permanently failing project does not
    // burn a walk slot every tick.
    let now = now_iso();
    let attempts = attempt_keys(pool).await;
    stale.retain(|(app, _, _)| {
        !attempts
            .get(&app.id)
            .is_some_and(|next| next.as_str() > now.as_str())
    });
    stale.sort_by(|(a, _, _), (b, _, _)| {
        (attempts.get(&a.id).map(String::as_str).unwrap_or(""), &a.id)
            .cmp(&(attempts.get(&b.id).map(String::as_str).unwrap_or(""), &b.id))
    });
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_WALKS));
    let walks = stale.into_iter().map(|(app, bucket, prefix)| {
        let semaphore = semaphore.clone();
        async move {
            let _permit = semaphore.acquire_owned().await.expect("walk semaphore");
            if Instant::now() >= tick_deadline {
                return WalkOutcome {
                    attempted: false,
                    sampled: false,
                    pages: 0,
                };
            }
            // The walk's own budget starts when it leaves the queue, so a
            // queued walk is not short-changed by earlier ones; the tick
            // deadline still bounds stragglers.
            let walk_deadline =
                (Instant::now() + budgets.walk).min(tick_deadline);
            // The sample belongs to the hour this walk starts, even if the
            // walk crosses the hour boundary (then it may serve briefly or
            // arrive already stale).
            let window = current_hour();
            let (measured, pages) = measure(cfg, &app, &bucket, &prefix, walk_deadline).await;
            let success = match measured {
                Some((r2_bytes, durable_bytes)) => {
                    let sample = ProjectSample {
                        r2_bytes,
                        durable_bytes,
                        sampled_at: now_iso(),
                        window,
                    };
                    match store(pool, &sample, &app.id).await {
                        Ok(()) => true,
                        Err(error) => {
                            tracing::warn!(project = %app.id, slug = %app.slug, error = %format!("{error:#}"), "storage usage store failed");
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
