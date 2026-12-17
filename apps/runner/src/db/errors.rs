//! Error issue folding, occurrence storage, and counting. Every row keys on
//! `(app_id, environment_id, …)` (`''` is production) so an environment's
//! issues never mix with production's.

use sqlx::SqlitePool;

use crate::models::ErrorEvent;
use crate::models::ErrorIssue;
use crate::models::IssueStatus;

use super::ISSUE_COLS;

/// Fold occurrences into their issue. The latest occurrence names the
/// issue (message, culprit); a resolved issue that fires after it was
/// resolved reopens as regressed. SET expressions read the pre-update row.
///
/// `count` is NOT accumulated here: on a replay the same occurrence would be
/// added again. It is derived from `app_error_hour` (which the tick replaces
/// per hour) by [`refresh_error_issue_count`]; the insert seeds it only for a
/// brand-new issue so a reader between the two never sees a missing count.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_error_issue(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    fingerprint: &str,
    kind: &str,
    message: &str,
    culprit: &str,
    handler: &str,
    source: &str,
    count: i64,
    first_us: i64,
    last_us: i64,
    sha: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        r#"INSERT INTO metrics.app_error_issue
           (app_id, environment_id, fingerprint, kind, message, culprit, handler, source, count,
            first_seen_us, last_seen_us, first_sha, last_sha)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
           ON CONFLICT (app_id, environment_id, fingerprint) DO UPDATE SET
             kind = CASE WHEN excluded.last_seen_us >= last_seen_us THEN excluded.kind ELSE kind END,
             message = CASE WHEN excluded.last_seen_us >= last_seen_us THEN excluded.message ELSE message END,
             culprit = CASE WHEN excluded.last_seen_us >= last_seen_us THEN excluded.culprit ELSE culprit END,
             handler = CASE WHEN excluded.last_seen_us >= last_seen_us THEN excluded.handler ELSE handler END,
             source = CASE WHEN excluded.last_seen_us >= last_seen_us THEN excluded.source ELSE source END,
             last_sha = CASE WHEN excluded.last_seen_us >= last_seen_us
                             THEN COALESCE(excluded.last_sha, last_sha) ELSE last_sha END,
             first_seen_us = min(first_seen_us, excluded.first_seen_us),
             last_seen_us = max(last_seen_us, excluded.last_seen_us),
             regressed = CASE WHEN status = 'resolved' AND excluded.last_seen_us > COALESCE(status_at_us, 0)
                              THEN 1 ELSE regressed END,
             status_at_us = CASE WHEN status = 'resolved' AND excluded.last_seen_us > COALESCE(status_at_us, 0)
                                 THEN excluded.last_seen_us ELSE status_at_us END,
             status = CASE WHEN status = 'resolved' AND excluded.last_seen_us > COALESCE(status_at_us, 0)
                           THEN 'open' ELSE status END"#,
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(fingerprint)
    .bind(kind)
    .bind(message)
    .bind(culprit)
    .bind(handler)
    .bind(source)
    .bind(count)
    .bind(first_us)
    .bind(last_us)
    .bind(sha)
    .bind(sha)
    .execute(pool)
    .await?;
    Ok(())
}

/// Recompute an issue's displayed count from its retained hour buckets. The
/// ingest replaces one hour's bucket at a time, so this stays exact across
/// re-reads and replays.
pub async fn refresh_error_issue_count(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    fingerprint: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE metrics.app_error_issue SET count = COALESCE( \
           (SELECT SUM(n) FROM metrics.app_error_hour WHERE app_id = ? AND environment_id = ? AND fingerprint = ?), 0) \
         WHERE app_id = ? AND environment_id = ? AND fingerprint = ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(fingerprint)
    .bind(app_id)
    .bind(environment_id)
    .bind(fingerprint)
    .execute(pool)
    .await?;
    Ok(())
}

/// REPLACE one hour-bucket of an issue's occurrences. The ingest recomputes
/// the hour from its boundary, so replace, never accumulate.
pub async fn set_error_hour(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    fingerprint: &str,
    bucket_hour: &str,
    n: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        r#"INSERT INTO metrics.app_error_hour (app_id, environment_id, fingerprint, bucket_hour, n)
           VALUES (?, ?, ?, ?, ?)
           ON CONFLICT (app_id, environment_id, fingerprint, bucket_hour) DO UPDATE SET n = excluded.n"#,
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(fingerprint)
    .bind(bucket_hour)
    .bind(n)
    .execute(pool)
    .await?;
    Ok(())
}
/// Add to one hour-bucket of an issue's occurrences. The live ingests
/// (beacons) have no boundary to recompute from, so unlike
/// [`set_error_hour`] their buckets accumulate.
pub async fn add_error_hour(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    fingerprint: &str,
    bucket_hour: &str,
    n: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        r#"INSERT INTO metrics.app_error_hour (app_id, environment_id, fingerprint, bucket_hour, n)
           VALUES (?, ?, ?, ?, ?)
           ON CONFLICT (app_id, environment_id, fingerprint, bucket_hour) DO UPDATE SET n = n + excluded.n"#,
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(fingerprint)
    .bind(bucket_hour)
    .bind(n)
    .execute(pool)
    .await?;
    Ok(())
}

pub struct NewErrorEvent<'a> {
    pub app_id: &'a str,
    pub environment_id: &'a str,
    pub fingerprint: &'a str,
    pub ts_us: i64,
    pub trace_id: &'a str,
    pub source: &'a str,
    pub handler: &'a str,
    pub cell: &'a str,
    pub kind: &'a str,
    pub message: &'a str,
    pub context: &'a str,
    pub frames: &'a str,
    pub logs: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    pub http_status: i64,
    pub browser: &'a str,
    pub os: &'a str,
    pub sha: &'a str,
    pub url: &'a str,
    pub release: &'a str,
    pub environment: &'a str,
}

/// Insert one occurrence unless the same one (issue + timestamp + trace) is
/// already stored. A re-read or replay of a window therefore adds only the
/// occurrences that were genuinely missing, and keeps the request context the
/// first ingest captured (the in-memory trace index is long gone on a replay).
/// A span ingested before its access line was tailed stores empty request
/// columns; the tail fills them with `backfill_error_request` when the line
/// lands, which is the only writer that touches a stored row's request.
pub async fn insert_error_event(pool: &SqlitePool, e: &NewErrorEvent<'_>) -> sqlx::Result<bool> {
    let result = sqlx::query(
        r#"INSERT INTO metrics.app_error_event
           (app_id, environment_id, fingerprint, ts_us, trace_id, source, handler, cell, kind, message,
            context, frames, logs, method, path, http_status, browser, os, sha,
            url, release, environment)
           SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
           WHERE NOT EXISTS (
             SELECT 1 FROM metrics.app_error_event
              WHERE app_id = ? AND environment_id = ? AND fingerprint = ? AND ts_us = ? AND trace_id = ?
           )"#,
    )
    .bind(e.app_id)
    .bind(e.environment_id)
    .bind(e.fingerprint)
    .bind(e.ts_us)
    .bind(e.trace_id)
    .bind(e.source)
    .bind(e.handler)
    .bind(e.cell)
    .bind(e.kind)
    .bind(e.message)
    .bind(e.context)
    .bind(e.frames)
    .bind(e.logs)
    .bind(e.method)
    .bind(e.path)
    .bind(e.http_status)
    .bind(e.browser)
    .bind(e.os)
    .bind(e.sha)
    .bind(e.url)
    .bind(e.release)
    .bind(e.environment)
    .bind(e.app_id)
    .bind(e.environment_id)
    .bind(e.fingerprint)
    .bind(e.ts_us)
    .bind(e.trace_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The request columns a late access-log line attaches to an occurrence.
pub struct ErrorRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub http_status: i64,
    pub browser: &'a str,
    pub os: &'a str,
}

/// Attach a late access-log line to an already-stored occurrence: fill the
/// request columns only where the ingesting tick found no request (a span
/// ingested before its access line was tailed). Never overwrites a context
/// the ingest captured. Returns the rows healed.
///
/// Scoped to the line's own app and environment and to telemetry
/// occurrences (`uncaught`, `logged`): an SDK or browser event carries a
/// caller-supplied trace id and its own URL-derived path, and another
/// app's occurrence sharing the trace id must never receive this app's
/// request.
/// Backfill inside an existing transaction/connection.
pub(crate) async fn backfill_error_request(
    conn: &mut sqlx::SqliteConnection,
    app_id: &str,
    environment_id: &str,
    trace_id: &str,
    request: &ErrorRequest<'_>,
) -> sqlx::Result<u64> {
    let res = sqlx::query(
        "UPDATE metrics.app_error_event \
         SET method = ?, path = ?, http_status = ?, browser = ?, os = ? \
         WHERE app_id = ? AND environment_id = ? AND trace_id = ? AND method = '' \
           AND source IN ('uncaught', 'logged')",
    )
    .bind(request.method)
    .bind(request.path)
    .bind(request.http_status)
    .bind(request.browser)
    .bind(request.os)
    .bind(app_id)
    .bind(environment_id)
    .bind(trace_id)
    .execute(&mut *conn)
    .await?;
    Ok(res.rows_affected())
}

/// Keep the newest `keep` occurrences of one issue.
pub async fn prune_error_events(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    fingerprint: &str,
    keep: i64,
) -> sqlx::Result<u64> {
    let res = sqlx::query(
        "DELETE FROM metrics.app_error_event WHERE app_id = ? AND environment_id = ? AND fingerprint = ? AND rowid NOT IN \
         (SELECT rowid FROM metrics.app_error_event WHERE app_id = ? AND environment_id = ? AND fingerprint = ? \
          ORDER BY ts_us DESC, rowid DESC LIMIT ?)",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(fingerprint)
    .bind(app_id)
    .bind(environment_id)
    .bind(fingerprint)
    .bind(keep)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Newest first, across all statuses when unset. `server` groups the
/// non-browser ingest sources without discarding the exact-source filters.
#[allow(clippy::too_many_arguments)]
pub async fn list_error_issues(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    status: Option<IssueStatus>,
    source: Option<&str>,
    limit: i64,
) -> sqlx::Result<Vec<ErrorIssue>> {
    sqlx::query_as::<_, ErrorIssue>(sqlx::AssertSqlSafe(format!(
        "SELECT {ISSUE_COLS} FROM metrics.app_error_issue \
         WHERE app_id = ?1 AND environment_id = ?2 AND (?3 IS NULL OR status = ?3) \
           AND (?4 IS NULL OR source = ?4 OR (?4 = 'server' AND source <> 'browser')) \
         ORDER BY last_seen_us DESC, fingerprint ASC LIMIT ?5"
    )))
    .bind(app_id)
    .bind(environment_id)
    .bind(status)
    .bind(source)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Issue counts per status, optionally narrowed to one ingest `source`
/// (same filter as [`list_error_issues`], so counts match the list).
/// Decoding the status as [`IssueStatus`] means a value no writer can
/// produce is a loud error instead of a count that the caller silently drops.
pub async fn count_error_issues(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    source: Option<&str>,
) -> sqlx::Result<Vec<(IssueStatus, i64)>> {
    sqlx::query_as(
        "SELECT status, count(*) FROM metrics.app_error_issue \
         WHERE app_id = ?1 AND environment_id = ?2 AND \
           (?3 IS NULL OR source = ?3 OR (?3 = 'server' AND source <> 'browser')) GROUP BY status",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(source)
    .fetch_all(pool)
    .await
}

/// Whether one fingerprint already has an issue in this scope (any
/// source). The browser ingest's cap admits known fingerprints always.
pub async fn error_issue_exists(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    fingerprint: &str,
) -> sqlx::Result<bool> {
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM metrics.app_error_issue \
         WHERE app_id = ? AND environment_id = ? AND fingerprint = ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(fingerprint)
    .fetch_optional(pool)
    .await?;
    Ok(row.is_some())
}

/// Distinct browser-source issues in this scope, excluding the overflow
/// fold-in itself. The visitor-writable beacon caps new browser issues at
/// this count; known fingerprints always update in place.
pub async fn count_browser_issues(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM metrics.app_error_issue \
         WHERE app_id = ? AND environment_id = ? AND source = 'browser' \
           AND fingerprint <> 'overflow-browser'",
    )
    .bind(app_id)
    .bind(environment_id)
    .fetch_one(pool)
    .await
}

pub async fn get_error_issue(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    fingerprint: &str,
) -> sqlx::Result<Option<ErrorIssue>> {
    sqlx::query_as::<_, ErrorIssue>(sqlx::AssertSqlSafe(format!(
        "SELECT {ISSUE_COLS} FROM metrics.app_error_issue WHERE app_id = ? AND environment_id = ? AND fingerprint = ?"
    )))
    .bind(app_id)
    .bind(environment_id)
    .bind(fingerprint)
    .fetch_optional(pool)
    .await
}

pub async fn list_error_events(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    fingerprint: &str,
) -> sqlx::Result<Vec<ErrorEvent>> {
    sqlx::query_as::<_, ErrorEvent>(
        "SELECT ts_us, trace_id, source, handler, cell, kind, message, context, frames, logs, \
                method, path, http_status, browser, os, sha, url, release, environment \
         FROM metrics.app_error_event WHERE app_id = ? AND environment_id = ? AND fingerprint = ? \
         ORDER BY ts_us DESC, rowid DESC",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(fingerprint)
    .fetch_all(pool)
    .await
}

/// Hourly counts since `since_hour` for every issue of an app:
/// (fingerprint, bucket_hour, n).
pub async fn list_error_hours(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    since_hour: &str,
) -> sqlx::Result<Vec<(String, String, i64)>> {
    sqlx::query_as(
        "SELECT fingerprint, bucket_hour, n FROM metrics.app_error_hour \
         WHERE app_id = ? AND environment_id = ? AND bucket_hour >= ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(since_hour)
    .fetch_all(pool)
    .await
}

/// Move a selection to `status` in one statement. `status_at_us` is the point a
/// resolved issue reopens after, and `regressed` is cleared because the flag
/// only means anything while the issue is `open` — a triage write says the
/// operator has seen it.
pub async fn set_error_status(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    fingerprints: &[&str],
    status: IssueStatus,
    at_us: i64,
) -> sqlx::Result<u64> {
    let mut query = sqlx::QueryBuilder::new("UPDATE metrics.app_error_issue SET status = ");
    query
        .push_bind(status)
        .push(", regressed = 0, status_at_us = ")
        .push_bind(at_us)
        .push(" WHERE app_id = ")
        .push_bind(app_id)
        .push(" AND environment_id = ")
        .push_bind(environment_id)
        .push(" AND fingerprint IN (");
    let mut ids = query.separated(", ");
    for &fp in fingerprints {
        ids.push_bind(fp);
    }
    ids.push_unseparated(")");
    Ok(query.build().execute(pool).await?.rows_affected())
}

/// Retention: occurrences and hour buckets past the window, and issues not
/// seen inside it. The surviving issues' `count` is recomputed from the
/// retained hour buckets in the same statement run, so a pruned lifetime
/// count never outlives the series it was derived from.
pub async fn prune_errors(
    pool: &SqlitePool,
    cutoff_us: i64,
    cutoff_hour: &str,
) -> sqlx::Result<u64> {
    let mut n = sqlx::query("DELETE FROM metrics.app_error_event WHERE ts_us < ?")
        .bind(cutoff_us)
        .execute(pool)
        .await?
        .rows_affected();
    n += sqlx::query("DELETE FROM metrics.app_error_hour WHERE bucket_hour < ?")
        .bind(cutoff_hour)
        .execute(pool)
        .await?
        .rows_affected();
    sqlx::query(
        "UPDATE metrics.app_error_issue SET count = COALESCE( \
           (SELECT SUM(h.n) FROM metrics.app_error_hour h \
            WHERE h.app_id = app_error_issue.app_id \
              AND h.environment_id = app_error_issue.environment_id \
              AND h.fingerprint = app_error_issue.fingerprint), 0) \
         WHERE last_seen_us >= ?",
    )
    .bind(cutoff_us)
    .execute(pool)
    .await?;
    n += sqlx::query("DELETE FROM metrics.app_error_issue WHERE last_seen_us < ?")
        .bind(cutoff_us)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(n)
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::{SqliteConnection, SqlitePoolOptions};

    use super::*;

    #[tokio::test]
    async fn error_issue_folds_and_regresses_after_resolve() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(|conn: &mut SqliteConnection, _| {
                Box::pin(async move {
                    crate::db::attach_metrics!(conn, ":memory:");
                    Ok::<_, sqlx::Error>(())
                })
            })
            .connect("sqlite::memory:")
            .await
            .expect("in-memory db");
        let up = |msg: &'static str, n: i64, at: i64, sha: &'static str| {
            let pool = pool.clone();
            async move {
                upsert_error_issue(
                    &pool,
                    "a",
                    "",
                    "fp",
                    "TypeError",
                    msg,
                    "f (w.js:1)",
                    "fetch",
                    "uncaught",
                    n,
                    at,
                    at,
                    Some(sha),
                )
                .await
                .expect("upsert");
                // The displayed count is derived from the per-hour buckets the
                // ingest replaces, so seed a distinct bucket per call, as a
                // chunk would.
                set_error_hour(&pool, "a", "", "fp", &format!("{at}"), n)
                    .await
                    .expect("hour");
                refresh_error_issue_count(&pool, "a", "", "fp")
                    .await
                    .expect("count");
            }
        };
        up("first", 2, 100, "s1").await;
        up("second", 3, 200, "s2").await;
        // A late batch from before the newest occurrence must not rename it.
        up("stale", 1, 150, "s0").await;
        let issue = get_error_issue(&pool, "a", "", "fp")
            .await
            .expect("get")
            .expect("issue");
        assert_eq!(issue.count, 6);
        assert_eq!(issue.message, "second");
        assert_eq!((issue.first_seen_us, issue.last_seen_us), (100, 200));
        assert_eq!(issue.first_sha.as_deref(), Some("s1"));
        assert_eq!(issue.last_sha.as_deref(), Some("s2"));
        assert_eq!(issue.status, IssueStatus::Open);

        set_error_status(&pool, "a", "", &["fp"], IssueStatus::Resolved, 300)
            .await
            .expect("resolve");
        // An occurrence from before the resolve (ingest lag) keeps it resolved.
        up("second", 1, 250, "s2").await;
        let issue = get_error_issue(&pool, "a", "", "fp")
            .await
            .expect("get")
            .expect("issue");
        assert_eq!(
            (issue.status, issue.regressed),
            (IssueStatus::Resolved, false)
        );
        // One after it reopens the issue as a regression.
        up("second", 1, 400, "s3").await;
        let issue = get_error_issue(&pool, "a", "", "fp")
            .await
            .expect("get")
            .expect("issue");
        assert_eq!((issue.status, issue.regressed), (IssueStatus::Open, true));

        // Ignored stays ignored however often it fires.
        set_error_status(&pool, "a", "", &["fp"], IssueStatus::Ignored, 500)
            .await
            .expect("ignore");
        up("second", 1, 600, "s3").await;
        let issue = get_error_issue(&pool, "a", "", "fp")
            .await
            .expect("get")
            .expect("issue");
        assert_eq!(
            (issue.status, issue.regressed),
            (IssueStatus::Ignored, false)
        );
        assert_eq!(issue.count, 9);
    }

    /// Retention must not leave a lifetime `count` behind after the hour
    /// buckets it was derived from are pruned: the surviving issue's count
    /// is recomputed in the same prune run (ROTH-6). Without the recompute
    /// the issue keeps reporting 5 occurrences whose series is gone.
    #[tokio::test]
    async fn prune_recomputes_the_surviving_issue_count() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(|conn: &mut SqliteConnection, _| {
                Box::pin(async move {
                    crate::db::attach_metrics!(conn, ":memory:");
                    Ok::<_, sqlx::Error>(())
                })
            })
            .connect("sqlite::memory:")
            .await
            .expect("in-memory db");
        upsert_error_issue(
            &pool,
            "a",
            "",
            "fp",
            "TypeError",
            "boom",
            "f (w.js:1)",
            "fetch",
            "uncaught",
            5,
            100,
            100,
            None,
        )
        .await
        .expect("upsert");
        set_error_hour(&pool, "a", "", "fp", "2026-01-01T00:00:00Z", 5)
            .await
            .expect("hour");
        refresh_error_issue_count(&pool, "a", "", "fp")
            .await
            .expect("count");
        // The issue survives (last_seen is recent); only its hour is past the
        // retention hour cutoff.
        prune_errors(&pool, 0, "2026-01-02T00:00:00Z")
            .await
            .expect("prune");
        let issue = get_error_issue(&pool, "a", "", "fp")
            .await
            .expect("get")
            .expect("issue survives");
        assert_eq!(issue.count, 0, "the count follows the retained series");
    }

    #[tokio::test]
    async fn same_fingerprint_in_two_environments_stays_separate() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(|conn: &mut SqliteConnection, _| {
                Box::pin(async move {
                    crate::db::attach_metrics!(conn, ":memory:");
                    Ok::<_, sqlx::Error>(())
                })
            })
            .connect("sqlite::memory:")
            .await
            .expect("in-memory db");
        for env in ["", "env-1"] {
            upsert_error_issue(
                &pool,
                "a",
                env,
                "fp",
                "TypeError",
                "boom",
                "f (w.js:1)",
                "fetch",
                "uncaught",
                1,
                100,
                100,
                Some("s1"),
            )
            .await
            .expect("upsert");
            set_error_hour(&pool, "a", env, "fp", "100", 1)
                .await
                .expect("hour");
            refresh_error_issue_count(&pool, "a", env, "fp")
                .await
                .expect("count");
        }
        set_error_status(&pool, "a", "", &["fp"], IssueStatus::Resolved, 200)
            .await
            .expect("resolve production");
        let prod = get_error_issue(&pool, "a", "", "fp")
            .await
            .expect("get")
            .expect("issue");
        let env = get_error_issue(&pool, "a", "env-1", "fp")
            .await
            .expect("get")
            .expect("issue");
        assert_eq!(prod.status, IssueStatus::Resolved);
        assert_eq!(env.status, IssueStatus::Open);
        assert_eq!(prod.count, 1);
        assert_eq!(env.count, 1);
        let counts = count_error_issues(&pool, "a", "env-1", None)
            .await
            .expect("counts");
        assert_eq!(counts, vec![(IssueStatus::Open, 1)]);
        let counts = count_error_issues(&pool, "a", "", None)
            .await
            .expect("counts");
        assert_eq!(counts, vec![(IssueStatus::Resolved, 1)]);
    }
}
