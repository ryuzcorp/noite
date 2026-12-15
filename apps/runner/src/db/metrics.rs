//! High-churn telemetry tables (spec T4.1): hourly counters, the log ring,
//! ingest watermarks, error rows and replay requests. All rows live in the
//! ATTACHed `metrics` database.
//!
//! Every per-environment table keys on `(app_id, environment_id, …)` where
//! `environment_id` is `''` for production (the brief's NULL/none is `''`:
//! SQLite allows duplicate NULLs in PKs, so NULL cannot be the none value).

use std::collections::BTreeMap;

use sqlx::{Sqlite, SqliteConnection, SqlitePool};

use crate::models::{new_id, now_iso, AppMetric};

/// Newest request of one fleet as epoch microseconds (the hourly counters keep
/// the exact stamp, not just the bucket), or None when it never served within
/// retention. The scale-to-zero sweep reads this: hour granularity would have
/// loosened idle detection by up to an hour.
///
/// The filter is the stamp, not the counter: a burst the tail skips still
/// touches the fleets it saw (`hourly::touch_request`, zero requests, stamp
/// only), so their idle clocks survive the skip. Memory-only rows keep a zero
/// stamp and stay invisible, exactly as before.
pub async fn last_request_us(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar::<_, Option<i64>>(
        r#"SELECT MAX(last_request_us) FROM metrics.app_hour
           WHERE app_id = ? AND environment_id = ? AND last_request_us > 0"#,
    )
    .bind(app_id)
    .bind(environment_id)
    .fetch_one(pool)
    .await
}

/// One fleet's hourly counters at or after `since_hour`, oldest first: one
/// indexed scan serves the whole dashboard window.
pub async fn list_app_metrics(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    since_hour: &str,
) -> sqlx::Result<Vec<AppMetric>> {
    sqlx::query_as::<_, AppMetric>(
        r#"SELECT app_id, bucket_hour AS bucket_ts, requests, errors, p50_ms, p95_ms,
                  mem_max_bytes AS memory_max_bytes,
                  CASE WHEN mem_samples > 0 THEN mem_sum_bytes / mem_samples ELSE 0 END
                    AS memory_avg_bytes,
                  cpu_ms
           FROM metrics.app_hour WHERE app_id = ? AND environment_id = ? AND bucket_hour >= ?
           ORDER BY bucket_hour ASC"#,
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(since_hour)
    .fetch_all(pool)
    .await
}

/// The counters one `app_hour` write carries. A whole-row replace (never an
/// increment): the caller owns the hour's state and writes it back every time
/// it changes, so a retried line cannot double count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct AppHourValues {
    pub requests: i64,
    pub errors: i64,
    pub p50_ms: i64,
    pub p95_ms: i64,
    pub mem_max_bytes: i64,
    /// The hour's cgroup samples as an exact (sum, count) pair. The mean is
    /// derived where it is read (`sum / count`): a stored average cannot be
    /// restored exactly, and every write here is a restore-then-rewrite.
    pub mem_sum_bytes: i64,
    pub mem_samples: i64,
    pub last_request_us: i64,
    pub cpu_ms: i64,
}

/// Column list of one `app_hour` row, in `AppHourValues` order.
const APP_HOUR_COLS: &str = "requests, errors, p50_ms, p95_ms, mem_max_bytes, \
     mem_sum_bytes, mem_samples, last_request_us, cpu_ms";

/// REPLACE one hour of counters. The replacement is the whole row from the
/// caller's accumulator, so writing the same state twice is exact.
pub async fn replace_app_hour(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    bucket_hour: &str,
    v: &AppHourValues,
) -> sqlx::Result<()> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO metrics.app_hour (app_id, environment_id, bucket_hour, {APP_HOUR_COLS}) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (app_id, environment_id, bucket_hour) DO UPDATE SET \
           requests = excluded.requests, errors = excluded.errors, \
           p50_ms = excluded.p50_ms, p95_ms = excluded.p95_ms, \
           mem_max_bytes = excluded.mem_max_bytes, \
           mem_sum_bytes = excluded.mem_sum_bytes, mem_samples = excluded.mem_samples, \
           last_request_us = excluded.last_request_us, cpu_ms = excluded.cpu_ms"
    )))
    .bind(app_id)
    .bind(environment_id)
    .bind(bucket_hour)
    .bind(v.requests)
    .bind(v.errors)
    .bind(v.p50_ms)
    .bind(v.p95_ms)
    .bind(v.mem_max_bytes)
    .bind(v.mem_sum_bytes)
    .bind(v.mem_samples)
    .bind(v.last_request_us)
    .bind(v.cpu_ms)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// REPLACE one latency histogram bucket's count (same replace rule as the row
/// it feeds).
pub async fn replace_app_hour_lat(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    bucket_hour: &str,
    bucket: i64,
    n: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        r#"INSERT INTO metrics.app_hour_lat (app_id, environment_id, bucket_hour, bucket, n)
           VALUES (?, ?, ?, ?, ?)
           ON CONFLICT (app_id, environment_id, bucket_hour, bucket) DO UPDATE SET n = excluded.n"#,
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(bucket_hour)
    .bind(bucket)
    .bind(n)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The stored counters of one hour, for re-seeding an accumulator after a
/// restart or an eviction.
pub async fn get_app_hour(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    bucket_hour: &str,
) -> sqlx::Result<Option<AppHourValues>> {
    sqlx::query_as::<_, AppHourValues>(sqlx::AssertSqlSafe(format!(
        "SELECT {APP_HOUR_COLS} FROM metrics.app_hour \
         WHERE app_id = ? AND environment_id = ? AND bucket_hour = ?"
    )))
    .bind(app_id)
    .bind(environment_id)
    .bind(bucket_hour)
    .fetch_optional(&mut *conn)
    .await
}

/// The stored histogram of one hour, as `(bucket, n)`.
pub async fn app_hour_lat(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    bucket_hour: &str,
) -> sqlx::Result<Vec<(i64, i64)>> {
    sqlx::query_as(
        "SELECT bucket, n FROM metrics.app_hour_lat \
         WHERE app_id = ? AND environment_id = ? AND bucket_hour = ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(bucket_hour)
    .fetch_all(&mut *conn)
    .await
}

/// One breakdown dimension of `app_hour_dim`: the access-log tail writes
/// browser/os/path/referrer; the browser-telemetry beacon writes
/// browser/os/referrer plus `spa_path` for SPA navigations. A fixed enum,
/// never user input, so the `kind` column carries no injection surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DimKind {
    Browser,
    Os,
    Path,
    Referrer,
    SpaPath,
}

impl DimKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::Os => "os",
            Self::Path => "path",
            Self::Referrer => "referrer",
            Self::SpaPath => "spa_path",
        }
    }
}

/// At most this many distinct values per (app, environment, hour, kind).
/// Path and referrer are attacker-controlled, so an unbounded hour could
/// otherwise grow a row per probe; the 51st distinct value counts under
/// [`DIM_OTHER`] instead. Browser and OS are bounded by the classifier
/// anyway and take the same path, so no caller branches on kind.
pub const DIM_MAX_VALUES: i64 = 50;
/// Overflow bucket for the [`DIM_MAX_VALUES`] cardinality cap: `(other)`
/// always fits, so a capped hour holds at most 51 rows per kind.
pub const DIM_OTHER: &str = "(other)";

/// Fold one served line's four classified values into the hour's breakdown,
/// inside the caller's transaction (the tail commits them with the line's
/// `app_hour` row and trace backfill, all or nothing). Each kind is one
/// `INSERT … ON CONFLICT DO UPDATE` upsert, so a retried line is exact: the
/// transaction either committed once or never did.
pub async fn record_hour_dims(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    bucket_hour: &str,
    dims: &[(DimKind, &str)],
) -> sqlx::Result<()> {
    // One read for every kind: a capped hour holds at most 4 × 51 rows, so
    // deciding the cap in memory beats one `COUNT` per kind.
    let existing: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, value FROM metrics.app_hour_dim \
         WHERE app_id = ? AND environment_id = ? AND bucket_hour = ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(bucket_hour)
    .fetch_all(&mut *conn)
    .await?;
    for (kind, value) in dims {
        let kind = kind.as_str();
        let mut distinct = 0;
        let mut known = false;
        for (k, v) in &existing {
            if k == kind {
                distinct += 1;
                if v == value {
                    known = true;
                }
            }
        }
        // A known value (including a stored `(other)`) always increments in
        // place; a new value past the cap joins `(other)` instead.
        let value = if known || distinct < DIM_MAX_VALUES {
            *value
        } else {
            DIM_OTHER
        };
        sqlx::query(
            "INSERT INTO metrics.app_hour_dim (app_id, environment_id, bucket_hour, kind, value, requests) \
             VALUES (?, ?, ?, ?, ?, 1) \
             ON CONFLICT (app_id, environment_id, bucket_hour, kind, value) DO UPDATE SET \
               requests = requests + 1",
        )
        .bind(app_id)
        .bind(environment_id)
        .bind(bucket_hour)
        .bind(kind)
        .bind(value)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Spend one unit of a DB-backed beacon budget and return the subject's
/// count for this window (post-increment). The caller compares against its
/// limit: past it, the beacon is refused 429 — the spent unit stays spent,
/// so a flooder keeps answering 429 without growing the table. Windows
/// older than `prune_before` are swept on the way so the table stays
/// bounded by live subjects.
pub async fn beacon_budget_hit(
    pool: &SqlitePool,
    subject: &str,
    window_start: &str,
    prune_before: &str,
) -> sqlx::Result<i64> {
    sqlx::query("DELETE FROM metrics.beacon_budget WHERE window_start < ?")
        .bind(prune_before)
        .execute(pool)
        .await?;
    let row: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO metrics.beacon_budget (subject, window_start, count) VALUES (?, ?, 1) \
         ON CONFLICT (subject, window_start) DO UPDATE SET count = count + 1 \
         RETURNING count",
    )
    .bind(subject)
    .bind(window_start)
    .fetch_optional(pool)
    .await?;
    Ok(row.map_or(1, |(n,)| n))
}

/// The per-client beacon-budget subject: HMAC-SHA256 of the client IP
/// keyed by the instance master key (the same root every other
/// sealed/derived secret uses, `Config::require_master_key`),
/// domain-separated with the app id as associated data — so the raw IP
/// never reaches the budget table and subjects cannot be enumerated
/// offline even though the IPv4 space is small. Fail-closed fallback:
/// with no master key loaded (test configs, a boot that has not set
/// one) or no attested IP, every client shares the per-project
/// `_shared` subject — honest degradation, never an unkeyed hash
/// pretending to be private; the per-project budget still bounds the
/// flood.
pub fn client_subject(
    cfg: &crate::config::Config,
    app_id: &str,
    client_ip: Option<&str>,
) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let shared = || format!("beacon-client:{app_id}:_shared");
    let Some(ip) = client_ip else {
        return shared();
    };
    let Some(key) = cfg.master_key.as_ref() else {
        return shared();
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("hmac accepts any key");
    mac.update(b"beacon-client-v1\n");
    mac.update(app_id.as_bytes());
    mac.update(b"\n");
    mac.update(ip.as_bytes());
    let digest = mac.finalize().into_bytes();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("beacon-client:{app_id}:{hex}")
}

/// The per-project beacon-budget subject.
pub fn project_subject(app_id: &str) -> String {
    format!("beacon-app:{app_id}")
}

/// One fleet's breakdown over the window: per-kind totals sorted by requests
/// desc, top 10 with the rest folded into a trailing `(other)`. One grouped
/// scan serves all four cards, like `list_app_metrics` serves the charts.
pub async fn list_hour_breakdown(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    since_hour: &str,
) -> sqlx::Result<crate::models::MetricsBreakdown> {
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT kind, value, SUM(requests) FROM metrics.app_hour_dim \
         WHERE app_id = ? AND environment_id = ? AND bucket_hour >= ? \
         GROUP BY kind, value",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(since_hour)
    .fetch_all(pool)
    .await?;
    let mut browsers = Vec::new();
    let mut os = Vec::new();
    let mut paths = Vec::new();
    let mut referrers = Vec::new();
    for (kind, value, requests) in rows {
        match kind.as_str() {
            "browser" => browsers.push((value, requests)),
            "os" => os.push((value, requests)),
            "path" => paths.push((value, requests)),
            "referrer" => referrers.push((value, requests)),
            _ => {}
        }
    }
    let entry = |(value, requests)| crate::models::BreakdownEntry { value, requests };
    Ok(crate::models::MetricsBreakdown {
        browsers: fold_top_ten(browsers).into_iter().map(entry).collect(),
        os: fold_top_ten(os).into_iter().map(entry).collect(),
        paths: fold_top_ten(paths).into_iter().map(entry).collect(),
        referrers: fold_top_ten(referrers).into_iter().map(entry).collect(),
    })
}

/// Sort one kind by requests desc (ties by value, so the order is stable),
/// keep the top 10 and fold the rest — plus any stored `(other)` the cap
/// wrote — into one trailing `(other)` entry.
fn fold_top_ten(mut entries: Vec<(String, i64)>) -> Vec<(String, i64)> {
    entries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    if entries.len() <= 10 {
        return entries;
    }
    let mut top: Vec<(String, i64)> = entries.drain(..10).collect();
    let mut other: i64 = entries.iter().map(|(_, n)| n).sum();
    if let Some(pos) = top.iter().position(|(v, _)| v == DIM_OTHER) {
        let (_, n) = top.remove(pos);
        other += n;
    }
    if other > 0 {
        top.push((DIM_OTHER.to_string(), other));
    }
    top
}

const MINUTE_US: i64 = 60_000_000;

pub async fn record_fleet_failure(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    ts_us: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO metrics.app_5xx_minute (app_id, environment_id, minute_us, n) \
                 VALUES (?, ?, ?, 1) ON CONFLICT(app_id, environment_id, minute_us) \
                 DO UPDATE SET n = n + 1",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(ts_us / MINUTE_US * MINUTE_US)
    .execute(conn)
    .await?;
    Ok(())
}

/// Include the cutoff minute and the current partial minute.
pub async fn fleet_failures_last_hour(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    now_us: i64,
) -> sqlx::Result<i64> {
    let minute = now_us / MINUTE_US * MINUTE_US;
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(n), 0) FROM metrics.app_5xx_minute \
        WHERE app_id = ? AND environment_id = ? AND minute_us BETWEEN ? AND ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(minute - 60 * MINUTE_US)
    .bind(minute)
    .fetch_one(pool)
    .await
}

/// Drop hourly counters past retention: the rows, every histogram bucket
/// that fed them, and the breakdown that rode the same lines.
pub async fn prune_app_hours(pool: &SqlitePool, older_than_hour: &str) -> sqlx::Result<u64> {
    let mut n = sqlx::query("DELETE FROM metrics.app_hour WHERE bucket_hour < ?")
        .bind(older_than_hour)
        .execute(pool)
        .await?
        .rows_affected();
    n += sqlx::query("DELETE FROM metrics.app_hour_lat WHERE bucket_hour < ?")
        .bind(older_than_hour)
        .execute(pool)
        .await?
        .rows_affected();
    n += sqlx::query("DELETE FROM metrics.app_hour_dim WHERE bucket_hour < ?")
        .bind(older_than_hour)
        .execute(pool)
        .await?
        .rows_affected();
    n += sqlx::query("DELETE FROM metrics.app_log_bytes_hour WHERE bucket_hour < ?")
        .bind(older_than_hour)
        .execute(pool)
        .await?
        .rows_affected();
    n += sqlx::query("DELETE FROM void_cas_gc_hour WHERE bucket_hour < ?")
        .bind(older_than_hour)
        .execute(pool)
        .await?
        .rows_affected();
    n += sqlx::query("DELETE FROM metrics.app_5xx_minute WHERE minute_us < unixepoch(?) * 1000000")
        .bind(older_than_hour)
        .execute(pool)
        .await?
        .rows_affected();
    for statement in [
        "DELETE FROM metrics.traffic_hour_status WHERE bucket_hour < ?",
        "DELETE FROM metrics.traffic_path_hour WHERE bucket_hour < ?",
        "DELETE FROM metrics.traffic_pageview_hour WHERE bucket_hour < ?",
        "DELETE FROM metrics.traffic_visitor WHERE day < unixepoch(?) / 86400",
        "DELETE FROM metrics.traffic_visitor_counter WHERE day < unixepoch(?) / 86400",
        "DELETE FROM metrics.traffic_visit_hour WHERE bucket_hour < ?",
        "DELETE FROM metrics.traffic_visit_key WHERE bucket_hour < ?",
    ] {
        n += sqlx::query(statement)
            .bind(older_than_hour)
            .execute(pool)
            .await?
            .rows_affected();
    }
    Ok(n)
}

/// Telemetry watermark persistence: slug -> the START of the last hour-chunk
/// committed (the ingest recomputes a whole hour from its boundary, so the
/// value is an hour mark, not a consumed microsecond). Written after a chunk's
/// rows persist; the runner SQLite lives on the data volume, so restarts
/// resume instead of resetting.
///
/// The key is a fleet key: a production slug, or `{slug}.{label}` for a
/// preview environment (each environment is its own fleet for watermarks).
pub async fn get_metric_watermarks(
    pool: &SqlitePool,
) -> sqlx::Result<std::collections::HashMap<String, i64>> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT slug, after_us FROM metrics.metric_watermark")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

pub async fn set_metric_watermarks(pool: &SqlitePool, marks: &[(String, i64)]) -> sqlx::Result<()> {
    for (slug, after_us) in marks {
        sqlx::query(
            "INSERT INTO metrics.metric_watermark (slug, after_us) VALUES (?, ?) \
             ON CONFLICT (slug) DO UPDATE SET after_us = excluded.after_us",
        )
        .bind(slug)
        .bind(after_us)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Drop one fleet's watermark (environment delete: labels can be reused, so a
/// deleted environment must not leave a watermark behind for its successor).
pub async fn delete_metric_watermarks_for(pool: &SqlitePool, slug: &str) -> sqlx::Result<u64> {
    let res = sqlx::query("DELETE FROM metrics.metric_watermark WHERE slug = ?")
        .bind(slug)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Escape a LIKE pattern's wildcards: slugs cannot carry them today, but a
/// tombstone predates no grammar, and an unescaped `%` would widen the wipe
/// past the slug's own fleet keys.
pub(crate) fn escape_like(slug: &str) -> String {
    let mut out = String::with_capacity(slug.len());
    for c in slug.chars() {
        if c == '\\' || c == '%' || c == '_' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Drop an app's watermark rows: its own fleet key plus every preview
/// environment's (`{slug}.{label}`). Slugs never contain `.`, so the prefix
/// only matches this slug's fleets. Runs on the purge resume pass, where the
/// environment rows (and their labels) are long gone and only the tombstone's
/// slug remains. Callers that still know the labels use the exact
/// [`delete_metric_watermarks_for`] per key instead.
pub async fn delete_metric_watermarks_for_slug(pool: &SqlitePool, slug: &str) -> sqlx::Result<u64> {
    let pattern = format!("{}.%", escape_like(slug));
    let res = sqlx::query(
        "DELETE FROM metrics.metric_watermark WHERE slug = ? OR slug LIKE ? ESCAPE '\\'",
    )
    .bind(slug)
    .bind(pattern)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// One pending telemetry replay request (`main.telemetry_replay`, one row).
/// `floor_us` 0 means the retention floor; `slug` None means every fleet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayRequest {
    pub floor_us: i64,
    pub slug: Option<String>,
    pub requested_at: String,
}

pub async fn get_telemetry_replay(pool: &SqlitePool) -> sqlx::Result<Option<ReplayRequest>> {
    let row: Option<(i64, Option<String>, String)> =
        sqlx::query_as("SELECT floor_us, slug, requested_at FROM main.telemetry_replay LIMIT 1")
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(floor_us, slug, requested_at)| ReplayRequest {
        floor_us,
        slug,
        requested_at,
    }))
}

/// Queue a replay. `requested_at` is the request's identity for one tick: it
/// carries a random suffix on top of the timestamp so two requests (even in
/// the same millisecond) are never conflated when the tick decides what it
/// has already rewound.
pub async fn set_telemetry_replay(
    pool: &SqlitePool,
    floor_us: i64,
    slug: Option<&str>,
) -> sqlx::Result<()> {
    let request = format!("{}#{}", now_iso(), &new_id()[..8]);
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM main.telemetry_replay")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO main.telemetry_replay (id, floor_us, slug, requested_at) VALUES (1, ?, ?, ?)",
    )
    .bind(floor_us)
    .bind(slug)
    .bind(&request)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Clear the replay row only when it still holds `requested_at`: a request
/// queued after the tick read the row is left in place for the next pass
/// instead of being deleted unapplied. Returns whether this request's row
/// was the one removed.
pub async fn clear_telemetry_replay_if(
    pool: &SqlitePool,
    requested_at: &str,
) -> sqlx::Result<bool> {
    let res = sqlx::query("DELETE FROM main.telemetry_replay WHERE id = 1 AND requested_at = ?")
        .bind(requested_at)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}

/// The trace → request join carried by an access-log line. `backfill` is set
/// when the error ingest stored an occurrence before the line landed.
pub struct AccessTrace<'a> {
    pub trace_id: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    pub http_status: i64,
    pub browser: &'a str,
    pub os: &'a str,
    pub backfill: bool,
}

/// Backfill a pending error occurrence with the request context its
/// access-log line carried, inside the caller's transaction (which also
/// carries the fleet's hourly counters and commits once). The tail persists
/// its log offset only after that commit: a failure leaves the line unread
/// instead of half-counted.
pub async fn backfill_trace_request(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    app_id: &str,
    environment_id: &str,
    trace: &AccessTrace<'_>,
) -> sqlx::Result<()> {
    if !trace.backfill {
        return Ok(());
    }
    crate::db::errors::backfill_error_request(
        tx,
        app_id,
        environment_id,
        trace.trace_id,
        &crate::db::ErrorRequest {
            method: trace.method,
            path: trace.path,
            http_status: trace.http_status,
            browser: trace.browser,
            os: trace.os,
        },
    )
    .await?;
    Ok(())
}

/// `source` values of `metrics.app_log_bytes_hour`: ingested OTel lines
/// (the `app_log` ring) and captured fleet stdout/stderr (the journal).
pub(crate) const LOG_BYTES_OTEL: &str = "otel";
pub(crate) const LOG_BYTES_JOURNAL: &str = "journal";
const LOG_HOUR_US: i64 = 3_600_000_000;

/// Epoch microseconds → UTC hour bucket (`…T07:00:00Z`), the window shape
/// the usage feed serves. Out-of-range stamps map to the epoch hour.
pub(crate) fn log_hour_bucket(ts_us: i64) -> String {
    match chrono::DateTime::from_timestamp_micros(ts_us) {
        Some(ts) => ts.format("%Y-%m-%dT%H:00:00Z").to_string(),
        None => "1970-01-01T00:00:00Z".to_string(),
    }
}

fn log_hour_start_us(ts_us: i64) -> i64 {
    ts_us.div_euclid(LOG_HOUR_US) * LOG_HOUR_US
}

/// The hour-aligned range covering `[from_us, to_us)` and every row stamp,
/// or `None` for an empty window with no rows (nothing to meter).
fn log_window_range(from_us: i64, to_us: i64, rows: &[(i64, String)]) -> Option<(i64, i64)> {
    let mut lo: Option<i64> = None;
    let mut hi: Option<i64> = None;
    if to_us > from_us {
        lo = Some(log_hour_start_us(from_us));
        hi = Some(log_hour_start_us(to_us - 1) + LOG_HOUR_US);
    }
    for (ts_us, _) in rows {
        let start = log_hour_start_us(*ts_us);
        lo = Some(lo.map_or(start, |lo: i64| lo.min(start)));
        hi = Some(hi.map_or(start + LOG_HOUR_US, |hi: i64| hi.max(start + LOG_HOUR_US)));
    }
    match (lo, hi) {
        (Some(lo), Some(hi)) => Some((lo, hi)),
        _ => None,
    }
}

/// Add per-hour byte totals to the durable aggregates on this connection
/// (a writer's transaction, so the counted lines and their bytes commit
/// together or not at all). Counts only — bodies never land here.
pub(crate) async fn add_log_bytes(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    source: &str,
    hours: &BTreeMap<String, i64>,
) -> sqlx::Result<()> {
    for (bucket, bytes) in hours {
        sqlx::query(
            "INSERT INTO metrics.app_log_bytes_hour \
             (app_id, environment_id, bucket_hour, source, bytes) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT(app_id, environment_id, bucket_hour, source) \
             DO UPDATE SET bytes = bytes + excluded.bytes",
        )
        .bind(app_id)
        .bind(environment_id)
        .bind(bucket)
        .bind(source)
        .bind(bytes)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// The `otel` totals of one ingest window: the supplied rows' UTF-8 byte
/// counts plus whatever the ring still holds for the same hours outside
/// the window. Ingest windows start hour-aligned (whole hour chunks plus
/// the trailing partial hour), so the outside share is the previous
/// chunk's tail of a boundary hour — and because the supplied rows are
/// re-derived from the source objects on every pass, a replay recomputes
/// the same totals instead of counting the window twice. Must be read
/// before the ring window is replaced.
async fn otel_window_totals(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    from_us: i64,
    to_us: i64,
    rows: &[(i64, String)],
    (lo_us, hi_us): (i64, i64),
) -> sqlx::Result<BTreeMap<String, i64>> {
    // LENGTH over a BLOB cast is the UTF-8 byte count; LENGTH of the TEXT
    // itself would count characters and undercount multibyte lines.
    let existing: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT ts_us, LENGTH(CAST(body AS BLOB)) FROM metrics.app_log \
         WHERE app_id = ? AND environment_id = ? AND ts_us >= ? AND ts_us < ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(lo_us)
    .bind(hi_us)
    .fetch_all(&mut *conn)
    .await?;
    let mut totals: BTreeMap<String, i64> = BTreeMap::new();
    for (ts_us, bytes) in existing {
        if ts_us < from_us || ts_us >= to_us {
            *totals.entry(log_hour_bucket(ts_us)).or_default() += bytes.max(0);
        }
    }
    for (ts_us, body) in rows {
        *totals.entry(log_hour_bucket(*ts_us)).or_default() += body.len() as i64;
    }
    Ok(totals)
}

/// Rewrite the `otel` aggregate rows covering `[lo_us, hi_us)` to exactly
/// `totals` (the range delete first, so an hour the window emptied stops
/// reporting instead of keeping its stale bytes).
async fn store_otel_log_bytes(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    lo_us: i64,
    hi_us: i64,
    totals: &BTreeMap<String, i64>,
) -> sqlx::Result<()> {
    if hi_us <= lo_us {
        return Ok(());
    }
    sqlx::query(
        "DELETE FROM metrics.app_log_bytes_hour \
         WHERE app_id = ? AND environment_id = ? AND source = ? \
           AND bucket_hour >= ? AND bucket_hour <= ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(LOG_BYTES_OTEL)
    .bind(log_hour_bucket(lo_us))
    .bind(log_hour_bucket(hi_us - 1))
    .execute(&mut *conn)
    .await?;
    for (bucket, bytes) in totals {
        sqlx::query(
            "INSERT INTO metrics.app_log_bytes_hour \
             (app_id, environment_id, bucket_hour, source, bytes) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(app_id)
        .bind(environment_id)
        .bind(bucket)
        .bind(LOG_BYTES_OTEL)
        .bind(bytes)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// REPLACE the ingested OTel log rows of one `[from_us, to_us)` window in the
/// per-app ring (spec T3.3), and rewrite the window's durable `otel` log
/// bytes to match (see [`otel_window_totals`]). The tick recomputes a whole
/// hour-chunk each pass, so it deletes the window before inserting: a
/// re-read or a replay leaves the same lines — and the same byte totals —
/// instead of appending duplicates. `rows` must lie inside the window.
pub async fn replace_app_logs(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    from_us: i64,
    to_us: i64,
    rows: &[(i64, String)],
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    let range = log_window_range(from_us, to_us, rows);
    let totals = match range {
        Some(bounds) => Some(
            otel_window_totals(
                &mut tx,
                app_id,
                environment_id,
                from_us,
                to_us,
                rows,
                bounds,
            )
            .await?,
        ),
        None => None,
    };
    sqlx::query(
        "DELETE FROM metrics.app_log WHERE app_id = ? AND environment_id = ? AND ts_us >= ? AND ts_us < ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(from_us)
    .bind(to_us)
    .execute(&mut *tx)
    .await?;
    for (ts_us, body) in rows {
        sqlx::query(
            "INSERT INTO metrics.app_log (app_id, environment_id, ts_us, body) VALUES (?, ?, ?, ?)",
        )
        .bind(app_id)
        .bind(environment_id)
        .bind(ts_us)
        .bind(body)
        .execute(&mut *tx)
        .await?;
    }
    if let (Some((lo_us, hi_us)), Some(totals)) = (range, totals) {
        store_otel_log_bytes(&mut tx, app_id, environment_id, lo_us, hi_us, &totals).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Meter one ingest window's `otel` log bytes without writing the ring:
/// the deep-replay path skips windows the 24 h ring would prune in the
/// same pass, but their bytes were still ingested and must still meter.
/// Same replace semantics as [`replace_app_logs`] — the totals are
/// recomputed from the supplied rows plus the ring's surviving rows for
/// the same hours outside the window, never accumulated.
pub async fn meter_app_log_window(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    from_us: i64,
    to_us: i64,
    rows: &[(i64, String)],
) -> sqlx::Result<()> {
    let Some((lo_us, hi_us)) = log_window_range(from_us, to_us, rows) else {
        return Ok(());
    };
    let mut tx = pool.begin().await?;
    let totals = otel_window_totals(
        &mut tx,
        app_id,
        environment_id,
        from_us,
        to_us,
        rows,
        (lo_us, hi_us),
    )
    .await?;
    store_otel_log_bytes(&mut tx, app_id, environment_id, lo_us, hi_us, &totals).await?;
    tx.commit().await?;
    Ok(())
}

/// One-time backfill of the durable log-byte aggregates from the raw rows
/// that predate them (the upgrade boot): every surviving `app_log` and
/// `app_log_journal` line is counted once, per source, and the marker row
/// commits in the same transaction, so a crash re-runs the whole source
/// and a second boot adds nothing. Bytes already pruned from the rings
/// before the upgrade cannot be recovered and stay uncounted.
///
/// Boot calls this right after `db::connect`, before the fleet log readers
/// and the metrics tick spawn: no writer can interleave, so the snapshot
/// and the marker are exact. Later calls no-op on the marker.
pub async fn backfill_log_bytes(pool: &SqlitePool) -> sqlx::Result<()> {
    for (source, table) in [
        (LOG_BYTES_OTEL, "metrics.app_log"),
        (LOG_BYTES_JOURNAL, "metrics.app_log_journal"),
    ] {
        let done: Option<String> =
            sqlx::query_scalar("SELECT source FROM metrics.log_bytes_backfill WHERE source = ?")
                .bind(source)
                .fetch_optional(pool)
                .await?;
        if done.is_some() {
            continue;
        }
        let rows: Vec<(String, String, i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT app_id, environment_id, ts_us, LENGTH(CAST(body AS BLOB)) \
                 FROM {table}"
        )))
        .fetch_all(pool)
        .await?;
        let mut grouped: BTreeMap<(String, String, String), i64> = BTreeMap::new();
        for (app_id, environment_id, ts_us, bytes) in rows {
            *grouped
                .entry((app_id, environment_id, log_hour_bucket(ts_us)))
                .or_default() += bytes.max(0);
        }
        let mut tx = pool.begin().await?;
        for ((app_id, environment_id, bucket), bytes) in &grouped {
            sqlx::query(
                "INSERT INTO metrics.app_log_bytes_hour \
                 (app_id, environment_id, bucket_hour, source, bytes) \
                 VALUES (?, ?, ?, ?, ?) \
                 ON CONFLICT(app_id, environment_id, bucket_hour, source) \
                 DO UPDATE SET bytes = bytes + excluded.bytes",
            )
            .bind(app_id)
            .bind(environment_id)
            .bind(bucket)
            .bind(source)
            .bind(bytes)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("INSERT INTO metrics.log_bytes_backfill (source) VALUES (?)")
            .bind(source)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Ring contents in chronological order (oldest first), like the old
/// `recent_logs` return.
pub async fn list_app_logs(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    since_us: i64,
    limit: i64,
) -> sqlx::Result<Vec<(i64, String)>> {
    sqlx::query_as(
        "SELECT ts_us, body FROM metrics.app_log \
         WHERE app_id = ? AND environment_id = ? AND ts_us >= ? ORDER BY ts_us ASC LIMIT ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(since_us)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Cap the ring per app and environment: last 24 h AND last 2,000 lines,
/// whichever is smaller (spec T3.3).
pub async fn prune_app_logs(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    cutoff_us: i64,
    keep: i64,
) -> sqlx::Result<u64> {
    let mut n = sqlx::query(
        "DELETE FROM metrics.app_log WHERE app_id = ? AND environment_id = ? AND ts_us < ?",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(cutoff_us)
    .execute(pool)
    .await?
    .rows_affected();
    // rowid is the insertion order: everything outside the newest `keep`.
    n += sqlx::query(
        "DELETE FROM metrics.app_log WHERE app_id = ? AND environment_id = ? AND rowid NOT IN \
         (SELECT rowid FROM metrics.app_log WHERE app_id = ? AND environment_id = ? \
          ORDER BY ts_us DESC, rowid DESC LIMIT ?)",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(app_id)
    .bind(environment_id)
    .bind(keep)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n)
}

/// Every metrics table keyed by `(app_id, …)`: one row per app (and
/// environment) instead of per slug, so the ids — never reused — stay exact
/// across a slug's delete and re-create. Both telemetry deletes below iterate
/// this list, so a table added to `schema.metrics.sql` only needs one entry
/// here (the schema-tie test below fails otherwise).
const APP_ID_TELEMETRY_TABLES: &[&str] = &[
    "metrics.app_hour",
    "metrics.app_hour_lat",
    "metrics.app_hour_dim",
    "metrics.app_5xx_minute",
    "metrics.app_log",
    "metrics.app_log_journal",
    "metrics.app_log_bytes_hour",
    "metrics.traffic_hour_status",
    "metrics.traffic_path_hour",
    "metrics.traffic_pageview_hour",
    "metrics.traffic_visitor",
    "metrics.traffic_visitor_counter",
    "metrics.traffic_visit_hour",
    "metrics.traffic_visit_key",
    "metrics.app_error_issue",
    "metrics.app_error_event",
    "metrics.app_error_hour",
    "metrics.metric_version",
];

/// Drop every telemetry row of one environment: the hourly counters, the
/// breakdown, the log ring, error issues/events/hours, and its metrics
/// version. Labels can be reused after a delete, so nothing may survive for
/// a successor.
pub async fn delete_environment_telemetry(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
) -> sqlx::Result<u64> {
    let mut n = 0;
    for table in APP_ID_TELEMETRY_TABLES {
        let res = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE app_id = ? AND environment_id = ?"
        )))
        .bind(app_id)
        .bind(environment_id)
        .execute(pool)
        .await?;
        n += res.rows_affected();
    }
    Ok(n)
}

/// Drop every telemetry row of one app, across all its environments: the
/// same tables [`delete_environment_telemetry`] clears per environment,
/// plus the app's beacon-budget counters (keyed by subject, not `app_id`,
/// so they cannot ride [`APP_ID_TELEMETRY_TABLES`]).
pub async fn delete_app_telemetry(pool: &SqlitePool, app_id: &str) -> sqlx::Result<u64> {
    let mut n = 0;
    for table in APP_ID_TELEMETRY_TABLES {
        let res = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE app_id = ?"
        )))
        .bind(app_id)
        .execute(pool)
        .await?;
        n += res.rows_affected();
    }
    // Beacon budgets expire hourly and prune on their own writes, but a
    // deleted app's subjects must not linger for a successor reusing the
    // id space: drop both subject shapes (`beacon-app:<app>` exact,
    // `beacon-client:<app>:…` by prefix — `substr`, never `LIKE`, so app
    // id bytes cannot act as wildcards).
    let app_subject = project_subject(app_id);
    let client_prefix = format!("beacon-client:{app_id}:");
    let res = sqlx::query(
        "DELETE FROM metrics.beacon_budget \
         WHERE subject = ? OR substr(subject, 1, ?) = ?",
    )
    .bind(&app_subject)
    .bind(client_prefix.len() as i64)
    .bind(&client_prefix)
    .execute(pool)
    .await?;
    n += res.rows_affected();
    Ok(n)
}

/// Seed one telemetry row per (table, environment) for tests that prove a
/// delete drops exactly its app's rows: production (`""`) plus `env_id` in
/// every [`APP_ID_TELEMETRY_TABLES`] table, plus the slug's own and the
/// `env_label` fleet's marks.
#[cfg(test)]
pub(crate) async fn seed_app_telemetry_rows(
    pool: &SqlitePool,
    app_id: &str,
    slug: &str,
    env_id: &str,
    env_label: &str,
) {
    let hour = "2026-11-13T07:00:00Z";
    for env in ["", env_id] {
        sqlx::query(
            "INSERT INTO metrics.app_hour (app_id, environment_id, bucket_hour, requests) \
             VALUES (?, ?, ?, 7)",
        )
        .bind(app_id)
        .bind(env)
        .bind(hour)
        .execute(pool)
        .await
        .expect("seed app_hour");
        sqlx::query(
            "INSERT INTO metrics.app_hour_lat (app_id, environment_id, bucket_hour, bucket, n) \
             VALUES (?, ?, ?, 3, 7)",
        )
        .bind(app_id)
        .bind(env)
        .bind(hour)
        .execute(pool)
        .await
        .expect("seed app_hour_lat");
        sqlx::query(
            "INSERT INTO metrics.app_hour_dim (app_id, environment_id, bucket_hour, kind, value, requests) \
             VALUES (?, ?, ?, 'path', '/x', 7)",
        )
        .bind(app_id)
        .bind(env)
        .bind(hour)
        .execute(pool)
        .await
        .expect("seed app_hour_dim");
        record_fleet_failure(
            &mut pool.acquire().await.expect("connection"),
            app_id,
            env,
            1,
        )
        .await
        .expect("seed minute");
        sqlx::query(
            "INSERT INTO metrics.app_log (app_id, environment_id, ts_us, body) VALUES (?, ?, 1, 'line')",
        )
        .bind(app_id)
        .bind(env)
        .execute(pool)
        .await
        .expect("seed app_log");
        sqlx::query(
            "INSERT INTO metrics.app_log_journal (app_id, environment_id, ts_us, stream, body) \
             VALUES (?, ?, 1, 'stderr', 'line')",
        )
        .bind(app_id)
        .bind(env)
        .execute(pool)
        .await
        .expect("seed log journal");
        sqlx::query(
            "INSERT INTO metrics.app_error_issue \
             (app_id, environment_id, fingerprint, kind, message, first_seen_us, last_seen_us) \
             VALUES (?, ?, 'fp', 'TypeError', 'boom', 1, 2)",
        )
        .bind(app_id)
        .bind(env)
        .execute(pool)
        .await
        .expect("seed app_error_issue");
        sqlx::query(
            "INSERT INTO metrics.app_error_event \
             (app_id, environment_id, fingerprint, ts_us, kind, message) \
             VALUES (?, ?, 'fp', 1, 'TypeError', 'boom')",
        )
        .bind(app_id)
        .bind(env)
        .execute(pool)
        .await
        .expect("seed app_error_event");
        sqlx::query(
            "INSERT INTO metrics.app_error_hour (app_id, environment_id, fingerprint, bucket_hour, n) \
             VALUES (?, ?, 'fp', ?, 1)",
        )
        .bind(app_id)
        .bind(env)
        .bind(hour)
        .execute(pool)
        .await
        .expect("seed app_error_hour");
        sqlx::query(
            "INSERT INTO metrics.metric_version (app_id, environment_id, version) VALUES (?, ?, 3)",
        )
        .bind(app_id)
        .bind(env)
        .execute(pool)
        .await
        .expect("seed metric_version");
    }
    for key in [slug.to_string(), format!("{slug}.{env_label}")] {
        sqlx::query("INSERT INTO metrics.metric_watermark (slug, after_us) VALUES (?, 1)")
            .bind(&key)
            .execute(pool)
            .await
            .expect("seed metric_watermark");
        sqlx::query(
            "INSERT INTO metrics.metric_compaction (slug, hour, compacted_at) \
             VALUES (?, '2026/11/13/07', '2026-11-13T08:00:00Z')",
        )
        .bind(&key)
        .execute(pool)
        .await
        .expect("seed metric_compaction");
    }
}

/// Rows left for `app_id` across every [`APP_ID_TELEMETRY_TABLES`] table.
#[cfg(test)]
pub(crate) async fn count_app_telemetry_rows(pool: &SqlitePool, app_id: &str) -> u64 {
    let mut n = 0;
    for table in APP_ID_TELEMETRY_TABLES {
        let c: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE app_id = ?"
        )))
        .bind(app_id)
        .fetch_one(pool)
        .await
        .expect("count telemetry");
        n += c as u64;
    }
    n
}

/// Watermark plus compaction rows left for `slug` and its `{slug}.{label}`
/// fleet keys.
#[cfg(test)]
pub(crate) async fn count_slug_mark_rows(pool: &SqlitePool, slug: &str) -> u64 {
    let pattern = format!("{}.%", escape_like(slug));
    let w: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM metrics.metric_watermark WHERE slug = ? OR slug LIKE ? ESCAPE '\\'",
    )
    .bind(slug)
    .bind(&pattern)
    .fetch_one(pool)
    .await
    .expect("count watermarks");
    let c: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM metrics.metric_compaction WHERE slug = ? OR slug LIKE ? ESCAPE '\\'",
    )
    .bind(slug)
    .bind(&pattern)
    .fetch_one(pool)
    .await
    .expect("count compactions");
    (w + c) as u64
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[tokio::test]
    async fn failures_cross_hour_boundaries_but_never_fleets() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        let now = 97 * MINUTE_US + 12_345;
        let mut conn = pool.acquire().await.unwrap();
        for (app, env, ago) in [
            ("a", "", 61),
            ("a", "", 60),
            ("a", "", 1),
            ("a", "", 1),
            ("a", "", 0),
            ("a", "", -1),
            ("a", "other", 1),
            ("b", "", 1),
        ] {
            record_fleet_failure(&mut conn, app, env, now - ago * MINUTE_US)
                .await
                .unwrap();
        }
        drop(conn);
        assert_eq!(
            fleet_failures_last_hour(pool, "a", "", now).await.unwrap(),
            4
        );
        prune_app_hours(pool, "1970-01-01T01:00:00Z").await.unwrap();
        assert_eq!(
            fleet_failures_last_hour(pool, "a", "", now).await.unwrap(),
            3
        );
        delete_environment_telemetry(pool, "a", "").await.unwrap();
        assert_eq!(
            fleet_failures_last_hour(pool, "a", "", now).await.unwrap(),
            0
        );
        assert_eq!(
            fleet_failures_last_hour(pool, "a", "other", now)
                .await
                .unwrap(),
            1
        );
    }

    /// P1: a replay queued while the tick was reading the row must not be
    /// deleted by the tick's later clear. The old unconditional `DELETE` did
    /// exactly that; the conditional clear only removes the request it ran.
    #[tokio::test]
    async fn a_replay_queued_between_read_and_clear_survives() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        set_telemetry_replay(&pool, 100, None)
            .await
            .expect("first replay");
        let first = get_telemetry_replay(&pool)
            .await
            .expect("readable")
            .expect("queued");
        // The CLI queues a second replay after the tick read `first`.
        set_telemetry_replay(&pool, 200, Some("blog"))
            .await
            .expect("second replay");
        let cleared = clear_telemetry_replay_if(&pool, &first.requested_at)
            .await
            .expect("conditional clear");
        assert!(!cleared, "the row now holds a different request");
        let pending = get_telemetry_replay(&pool)
            .await
            .expect("readable")
            .expect("the queued replay survives");
        assert_eq!(pending.floor_us, 200);
        assert_eq!(pending.slug.as_deref(), Some("blog"));
        assert_ne!(pending.requested_at, first.requested_at);
        // The request that did run settles normally.
        assert!(clear_telemetry_replay_if(&pool, &pending.requested_at)
            .await
            .expect("clear"));
        assert!(get_telemetry_replay(&pool).await.expect("read").is_none());
    }

    /// Two requests in the same millisecond are still distinct identities.
    #[tokio::test]
    async fn replay_requests_have_unique_identities() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        set_telemetry_replay(&pool, 1, None).await.expect("first");
        let first = get_telemetry_replay(&pool)
            .await
            .expect("read")
            .expect("row");
        set_telemetry_replay(&pool, 2, None).await.expect("second");
        let second = get_telemetry_replay(&pool)
            .await
            .expect("read")
            .expect("row");
        assert_ne!(first.requested_at, second.requested_at);
    }

    /// A file-backed database: the metrics tables live in the ATTACHed
    /// sibling file, which an in-memory pool would give a private copy of to
    /// each connection.
    pub(in crate::db) struct FileDb {
        pub(in crate::db) pool: SqlitePool,
        dir: std::path::PathBuf,
    }

    impl Drop for FileDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl FileDb {
        pub(in crate::db) async fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("noite-dims-{}", crate::models::new_id()));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let pool = crate::db::connect(&format!(
                "sqlite:{}?mode=rwc",
                dir.join("noite.sqlite").display()
            ))
            .await
            .expect("file db");
            Self { pool, dir }
        }
    }
    async fn record_dims(pool: &SqlitePool, hour: &str, kind: DimKind, value: &str, times: i64) {
        for _ in 0..times {
            let mut conn = pool.acquire().await.expect("connection");
            record_hour_dims(&mut conn, "app", "", hour, &[(kind, value)])
                .await
                .expect("record");
        }
    }

    async fn dim_rows(pool: &SqlitePool) -> Vec<(String, String, String, i64)> {
        sqlx::query_as(
            "SELECT app_id, kind, value, requests FROM metrics.app_hour_dim ORDER BY kind, value",
        )
        .fetch_all(pool)
        .await
        .expect("read dims")
    }

    /// The cardinality cap: 60 distinct paths in one hour keep 50 values and
    /// fold the other 10 into `(other)`, so scan noise cannot grow the table
    /// without bound.
    #[tokio::test]
    async fn dim_values_cap_at_fifty_plus_other() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        let hour = "2026-11-13T07:00:00Z";
        for i in 0..60 {
            record_dims(pool, hour, DimKind::Path, &format!("/p{i:02}"), 1).await;
        }
        let rows = dim_rows(pool).await;
        assert_eq!(rows.len(), 51, "50 values plus the overflow bucket");
        let other = rows
            .iter()
            .find(|(_, k, v, _)| k == "path" && v == "(other)")
            .expect("overflow counts under (other)");
        assert_eq!(other.3, 10, "the 10 values past the cap land in (other)");
        // A repeat of a known value still increments in place past the cap.
        record_dims(pool, hour, DimKind::Path, "/p00", 1).await;
        let rows = dim_rows(pool).await;
        assert_eq!(rows.len(), 51, "no new row for a known value");
        let first = rows
            .iter()
            .find(|(_, k, v, _)| k == "path" && v == "/p00")
            .expect("known value");
        assert_eq!(first.3, 2);
    }

    /// The read fold: per-kind totals over the window, top 10 with the rest
    /// in a trailing `(other)` — merged with a stored `(other)` when the cap
    /// already wrote one.
    #[tokio::test]
    async fn breakdown_read_folds_top_ten_plus_other() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        // Twelve path values spread over two hours: window totals 1..12.
        for (i, hour) in (0..12).zip(
            std::iter::repeat_n("2026-11-13T07:00:00Z", 6)
                .chain(std::iter::repeat_n("2026-11-13T08:00:00Z", 6)),
        ) {
            record_dims(pool, hour, DimKind::Path, &format!("/p{i:02}"), i + 1).await;
        }
        // One small browser slice, and an old hour outside the window.
        record_dims(pool, "2026-11-13T08:00:00Z", DimKind::Browser, "Chrome", 4).await;
        record_dims(pool, "2026-11-01T00:00:00Z", DimKind::Path, "/stale", 99).await;
        let got = list_hour_breakdown(pool, "app", "", "2026-11-01T01:00:00Z")
            .await
            .expect("read");
        let paths: Vec<(&str, i64)> = got
            .paths
            .iter()
            .map(|e| (e.value.as_str(), e.requests))
            .collect();
        assert_eq!(paths.len(), 11, "top 10 plus the folded rest");
        assert!(
            paths[..10].windows(2).all(|w| w[0].1 >= w[1].1),
            "sorted by requests desc: {paths:?}"
        );
        assert_eq!(paths[10], ("(other)", 1 + 2), "the tail folds into (other)");
        assert!(
            !paths.iter().any(|(v, _)| *v == "/stale"),
            "hours before the window stay out"
        );
        assert_eq!(
            got.browsers,
            vec![crate::models::BreakdownEntry {
                value: "Chrome".to_string(),
                requests: 4
            }]
        );
        assert!(got.os.is_empty() && got.referrers.is_empty());
    }

    /// A stored `(other)` from the write cap merges with the folded rest
    /// instead of producing two overflow entries.
    #[tokio::test]
    async fn breakdown_read_merges_a_stored_other() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        let hour = "2026-11-13T07:00:00Z";
        // 60 distinct paths: the cap stores 50 values plus `(other)` = 10.
        for i in 0..60 {
            record_dims(pool, hour, DimKind::Path, &format!("/p{i:02}"), 1).await;
        }
        let got = list_hour_breakdown(pool, "app", "", "2026-11-01T01:00:00Z")
            .await
            .expect("read");
        let others: Vec<&crate::models::BreakdownEntry> =
            got.paths.iter().filter(|e| e.value == "(other)").collect();
        assert_eq!(others.len(), 1, "one overflow entry, trailing: {got:?}");
        assert_eq!(got.paths.last().expect("non-empty").value, "(other)");
        let total: i64 = got.paths.iter().map(|e| e.requests).sum();
        assert_eq!(total, 60, "every request still counts somewhere");
    }

    /// Retention and environment delete mirror `app_hour`: dims prune with
    /// the hour and vanish with the environment, so a reused label starts
    /// clean.
    #[tokio::test]
    async fn prune_and_env_delete_drop_dims() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        record_dims(pool, "2026-10-01T00:00:00Z", DimKind::Path, "/old", 2).await;
        record_dims(pool, "2026-11-13T07:00:00Z", DimKind::Path, "/new", 3).await;
        sqlx::query(
            "INSERT INTO void_cas_gc_hour (project_id, bucket_hour, blobs, bytes) VALUES \
             ('app', '2026-10-01T00:00:00Z', 1, 1), ('app', '2026-11-13T07:00:00Z', 1, 1)",
        )
        .execute(pool)
        .await
        .expect("gc hours");
        let pruned = prune_app_hours(pool, "2026-11-01T00:00:00Z")
            .await
            .expect("prune");
        assert!(
            pruned >= 2,
            "old dim and GC hour rows prune with their hour"
        );
        let rows = dim_rows(pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2, "/new");
        let gc_hours: Vec<String> =
            sqlx::query_scalar("SELECT bucket_hour FROM void_cas_gc_hour ORDER BY bucket_hour")
                .fetch_all(pool)
                .await
                .expect("gc hours");
        assert_eq!(gc_hours, vec!["2026-11-13T07:00:00Z".to_string()]);
        delete_environment_telemetry(pool, "app", "")
            .await
            .expect("delete");
        assert!(dim_rows(pool).await.is_empty());
    }
    async fn log_byte_rows(pool: &SqlitePool, app_id: &str) -> Vec<(String, String, String, i64)> {
        sqlx::query_as(
            "SELECT bucket_hour, environment_id, source, bytes \
             FROM metrics.app_log_bytes_hour WHERE app_id = ? \
             ORDER BY bucket_hour, environment_id, source",
        )
        .bind(app_id)
        .fetch_all(pool)
        .await
        .expect("read log bytes")
    }

    /// The durable `otel` totals follow the ring's replace semantics: a
    /// replayed window recounts nothing, a rewritten window replaces, a
    /// meter-only deep window counts without touching the ring, and the
    /// one-time backfill counts surviving raw rows exactly once. Hourly
    /// retention prunes the aggregates with `app_hour`.
    #[tokio::test]
    async fn log_bytes_replay_meter_backfill_and_prune_are_exact() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        let hour_us = 3_600_000_000_i64;
        let ts = chrono::DateTime::parse_from_rfc3339("2026-01-05T07:00:00Z")
            .expect("valid")
            .timestamp_micros();
        let rows = vec![(ts + 1, "héllo".to_string()), (ts + 2, "x".to_string())];
        replace_app_logs(pool, "app", "", ts, ts + hour_us, &rows)
            .await
            .expect("replace");
        replace_app_logs(pool, "app", "", ts, ts + hour_us, &rows)
            .await
            .expect("replay");
        assert_eq!(
            log_byte_rows(pool, "app").await,
            vec![(
                "2026-01-05T07:00:00Z".to_string(),
                String::new(),
                "otel".to_string(),
                7
            )],
            "replay must not double count (héllo is 6 UTF-8 bytes)"
        );
        // A rewritten window replaces the hour wholesale.
        replace_app_logs(
            pool,
            "app",
            "",
            ts,
            ts + hour_us,
            &[(ts + 1, "ab".to_string())],
        )
        .await
        .expect("rewrite");
        assert_eq!(
            log_byte_rows(pool, "app").await[0].3,
            2,
            "the rewrite replaces, never accumulates"
        );
        // Meter-only (deep replay): counts the old hour, twice is still once.
        let old = vec![(ts - hour_us + 5, "old!".to_string())];
        meter_app_log_window(pool, "app", "", ts - hour_us, ts, &old)
            .await
            .expect("meter");
        meter_app_log_window(pool, "app", "", ts - hour_us, ts, &old)
            .await
            .expect("meter replay");
        let got = log_byte_rows(pool, "app").await;
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, "2026-01-05T06:00:00Z");
        assert_eq!(got[0].3, 4);
        // Raw rows written before the aggregates existed (direct inserts,
        // as an older binary left them) backfill exactly once.
        sqlx::query(
            "INSERT INTO metrics.app_log (app_id, environment_id, ts_us, body) VALUES ('legacy', '', ?, 'raw→')",
        )
        .bind(ts + 9)
        .execute(pool)
        .await
        .expect("seed legacy otel");
        sqlx::query(
            "INSERT INTO metrics.app_log_journal (app_id, environment_id, ts_us, stream, body) VALUES ('legacy', '', ?, 'stderr', 'jä')",
        )
        .bind(ts + 9)
        .execute(pool)
        .await
        .expect("seed legacy journal");
        backfill_log_bytes(pool).await.expect("backfill");
        backfill_log_bytes(pool).await.expect("backfill again");
        assert_eq!(
            log_byte_rows(pool, "legacy").await,
            vec![
                (
                    "2026-01-05T07:00:00Z".to_string(),
                    String::new(),
                    "journal".to_string(),
                    3
                ),
                (
                    "2026-01-05T07:00:00Z".to_string(),
                    String::new(),
                    "otel".to_string(),
                    6
                ),
            ],
            "raw→ is 6 UTF-8 bytes, jä is 3; counted once each"
        );
        // Hourly retention prunes aggregates with the counters they ride.
        prune_app_hours(pool, "2026-01-05T07:00:00Z")
            .await
            .expect("prune hours");
        let got = log_byte_rows(pool, "app").await;
        assert_eq!(got.len(), 1, "the 06:00 aggregate prunes with its hour");
        assert_eq!(got[0].0, "2026-01-05T07:00:00Z");
    }

    /// The app delete also purges the app's beacon-budget subjects
    /// (both shapes), leaving every other app's counters untouched.
    #[tokio::test]
    async fn delete_app_telemetry_purges_beacon_budgets() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        for subject in [
            project_subject("app"),
            "beacon-client:app:abc123".to_string(),
            "beacon-client:app:_shared".to_string(),
            project_subject("other"),
            "beacon-client:other:abc123".to_string(),
        ] {
            sqlx::query(
                "INSERT INTO metrics.beacon_budget (subject, window_start, count) \
                 VALUES (?, '2026-11-13T07:00:00Z', 3)",
            )
            .bind(subject)
            .execute(pool)
            .await
            .expect("seed budget");
        }
        delete_app_telemetry(pool, "app").await.expect("delete");
        let left: Vec<String> =
            sqlx::query_scalar("SELECT subject FROM metrics.beacon_budget ORDER BY subject")
                .fetch_all(pool)
                .await
                .expect("remaining");
        assert_eq!(
            left,
            vec![
                "beacon-app:other".to_string(),
                "beacon-client:other:abc123".to_string()
            ]
        );
    }

    /// The app-id purge covers every `app_id`-keyed metrics table: parse the
    /// schema's `CREATE TABLE` names and fail when a new `app_id` table is
    /// not in [`APP_ID_TELEMETRY_TABLES`] (or a listed table is gone from
    /// the schema), so a future table cannot be forgotten in one delete.
    #[test]
    fn app_telemetry_tables_cover_the_schema() {
        let schema = include_str!("../../schema.metrics.sql");
        let mut app_tables: Vec<&str> = Vec::new();
        let mut rest = schema;
        while let Some(start) = rest.find("CREATE TABLE") {
            let after = &rest[start..];
            let end = after.find(';').expect("each CREATE TABLE ends");
            let def = &after[..end];
            let name = def
                .split_whitespace()
                .nth(5)
                .expect("CREATE TABLE IF NOT EXISTS metrics.<name>");
            let table = name.strip_prefix("metrics.").expect("metrics schema");
            if def.contains("app_id") {
                app_tables.push(table);
            }
            rest = &after[end + 1..];
        }
        let mut covered: Vec<&str> = APP_ID_TELEMETRY_TABLES
            .iter()
            .map(|t| t.strip_prefix("metrics.").expect("metrics prefix"))
            .collect();
        covered.sort_unstable();
        app_tables.sort_unstable();
        assert_eq!(
            covered, app_tables,
            "every app_id-keyed table in schema.metrics.sql must be purged"
        );
    }

    /// The slug-prefix mark deletes never cross slug boundaries: each slug
    /// takes itself and its `{slug}.{label}` fleet keys, and a pre-grammar
    /// mark key carrying LIKE wildcards matches literally instead of widening
    /// the wipe — `100%` must not take `100x.y`, `a_b` must not take
    /// `axb.label`.
    #[tokio::test]
    async fn slug_mark_deletes_do_not_cross_slug_boundaries() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        for key in [
            "foo",
            "foo.staging",
            "foo-bar",
            "foobar",
            "100%",
            "100%.label",
            "100x",
            "100x.y",
            "1000",
            "a_b",
            "a_b.label",
            "axb",
            "axb.label",
        ] {
            sqlx::query("INSERT INTO metrics.metric_watermark (slug, after_us) VALUES (?, 1)")
                .bind(key)
                .execute(pool)
                .await
                .expect("seed watermark");
            sqlx::query(
                "INSERT INTO metrics.metric_compaction (slug, hour, compacted_at) \
                 VALUES (?, '2026/11/13/07', '2026-11-13T08:00:00Z')",
            )
            .bind(key)
            .execute(pool)
            .await
            .expect("seed compaction");
        }
        for slug in ["foo", "100%", "a_b"] {
            assert_eq!(
                delete_metric_watermarks_for_slug(pool, slug)
                    .await
                    .expect("watermarks"),
                2,
                "only {slug} and its environment fleet key go"
            );
            assert_eq!(
                crate::db::delete_compactions_for_slug(pool, slug)
                    .await
                    .expect("compactions"),
                2,
                "only {slug} and its environment fleet key go"
            );
        }
        for key in [
            "foo-bar",
            "foobar",
            "100x",
            "100x.y",
            "1000",
            "axb",
            "axb.label",
        ] {
            let w: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM metrics.metric_watermark WHERE slug = ?")
                    .bind(key)
                    .fetch_one(pool)
                    .await
                    .expect("watermark survivor");
            let c: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM metrics.metric_compaction WHERE slug = ?")
                    .bind(key)
                    .fetch_one(pool)
                    .await
                    .expect("compaction survivor");
            assert_eq!((w, c), (1, 1), "neighbour slug {key} keeps its marks");
        }
    }
}
