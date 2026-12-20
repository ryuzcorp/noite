//! Persistent per-project fleet stdout/stderr journal.
//!
//! The fleet supervisor's readers (`crate::telemetry::logs`) hand each captured line to
//! a writer task that batches inserts here, so a slow or broken database
//! never blocks a pipe drain. `seq` is a real SQLite `AUTOINCREMENT` key:
//! globally monotone and never reused, even after pruning, so a reader's
//! `sinceSeq` cursor stays stable across restarts and retention.
//!
//! Scope is `(app_id, environment_id)` with `''` for production, the same
//! convention as `db::errors`/`db::metrics`. Callers bind the ids the fleet
//! spawned with — never a slug lookup — so a deleted slug recreated for a
//! new project cannot mix another project's lines into the journal.
//!
//! This journal holds fleet process output only. Ingested telemetry lines
//! keep their separate home in `metrics.app_log` (window-replaced by the
//! metrics tick); nothing here reads or writes that table.

use std::collections::BTreeMap;

use anyhow::bail;
use serde::{Deserialize, Serialize};
use sqlx::sqlite::Sqlite;
use sqlx::SqlitePool;

/// One captured fleet stream. Fleet output has exactly these two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    Stdout,
    Stderr,
}

impl LogStream {
    pub fn as_str(self) -> &'static str {
        match self {
            LogStream::Stdout => "stdout",
            LogStream::Stderr => "stderr",
        }
    }

    fn from_db(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "stdout" => Ok(LogStream::Stdout),
            "stderr" => Ok(LogStream::Stderr),
            other => bail!("unknown log stream in journal: {other}"),
        }
    }
}

/// A level a caller may filter by (see [`classify_level`]): `error`/`warn`
/// are the embedded level, and `info` is the catch-all below warn (Outer
/// semantics) — INFO, TRACE, DEBUG, console LOG and unprefixed plain
/// lines all count as info.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
        }
    }
}

/// Page query for [`page`], in camelCase wire names.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase", default)]
pub struct LogQuery {
    /// Preview environment scope as requested on the wire. The API layer
    /// resolves this (see `telemetry_scope`) and passes the resolved
    /// environment id to [`page`] separately; `page` keys on that argument,
    /// never on this field, so an unresolved label can never widen scope.
    #[param(required = false)]
    pub environment_id: Option<String>,
    /// Exclusive lower cursor: lines with `seq > since_seq`, oldest first.
    #[param(required = false)]
    pub since_seq: Option<i64>,
    /// Exclusive upper cursor: lines with `seq < before_seq`, newest
    /// `limit` lines back, returned chronologically.
    #[param(required = false)]
    pub before_seq: Option<i64>,
    /// Case-insensitive substring match on the line body.
    #[param(required = false)]
    pub q: Option<String>,
    #[param(value_type = Option<String>)]
    pub stream: Option<LogStream>,
    #[param(value_type = Option<String>)]
    pub level: Option<LogLevel>,
    /// Inclusive millisecond bounds on the line's capture time.
    #[param(required = false)]
    pub from_ms: Option<i64>,
    #[param(required = false)]
    pub to_ms: Option<i64>,
    /// Page size, 1..=500; absent means [`DEFAULT_LIMIT`].
    #[param(required = false, minimum = 1, maximum = 500)]
    pub limit: Option<u32>,
}

pub const DEFAULT_LIMIT: u32 = 100;
pub const MAX_LIMIT: u32 = 500;
pub const MAX_Q_CHARS: usize = 200;
/// Lines kept per `(app_id, environment_id)` by the writer-side prune
/// between retention sweeps (the same bound the telemetry log ring uses).
pub const KEEP_LINES_PER_SCOPE: i64 = 2_000;
/// Hard bound on one stored line's body bytes. A fleet emitting a single
/// endless line must not become an unbounded allocation or DB row: lines
/// past this are cut at a char boundary (capture-side too, in crate::telemetry::logs).
pub const MAX_LINE_BYTES: usize = 16 * 1024;

impl LogQuery {
    /// Validate the query on its own, before any authorization or DB work,
    /// so an API layer can map a failure to a 400 without calling [`page`].
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.since_seq.is_some() && self.before_seq.is_some() {
            bail!("sinceSeq and beforeSeq are mutually exclusive");
        }
        if let Some(seq) = self.since_seq {
            if seq < 0 {
                bail!("sinceSeq must not be negative");
            }
        }
        if let Some(seq) = self.before_seq {
            if seq < 0 {
                bail!("beforeSeq must not be negative");
            }
        }
        if let Some(limit) = self.limit {
            if limit == 0 || limit > MAX_LIMIT {
                bail!("limit must be between 1 and {MAX_LIMIT}");
            }
        }
        if let Some(q) = &self.q {
            if q.chars().count() > MAX_Q_CHARS {
                bail!("q must be at most {MAX_Q_CHARS} characters");
            }
        }
        if let Some(from) = self.from_ms {
            if from.checked_mul(1_000).is_none() {
                bail!("fromMs out of range");
            }
        }
        if let Some(to) = self.to_ms {
            if to
                .checked_add(1)
                .and_then(|ms| ms.checked_mul(1_000))
                .is_none()
            {
                bail!("toMs out of range");
            }
        }
        if let (Some(from), Some(to)) = (self.from_ms, self.to_ms) {
            if from > to {
                bail!("fromMs must not be greater than toMs");
            }
        }
        Ok(())
    }

    fn limit_of(limit: Option<u32>) -> i64 {
        i64::from(limit.unwrap_or(DEFAULT_LIMIT))
    }
}

/// One journal line as returned by [`page`]: exactly these fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub seq: i64,
    pub ts_us: i64,
    pub stream: LogStream,
    pub body: String,
}

/// One line handed to [`insert_lines`] by the capture writer.
pub struct NewLogLine {
    /// Actual capture time, epoch microseconds.
    pub ts_us: i64,
    pub stream: LogStream,
    pub body: String,
}

/// The effective filter level of one fleet line: `error` or `warn` when
/// an embedded prefix says so, otherwise `info` — mirroring Outer's
/// `line_level`. Fleet lines are tracing-shaped —
/// `2026-…Z ERROR cello::x: msg` — optionally behind an ISO timestamp, and
/// Cello logs a Worker's `console.*` at INFO under `cell_console` with the
/// console method as the first word (`INFO cell_console: ERROR …`), which
/// is the level that counts. INFO/TRACE/DEBUG/LOG and lines with no
/// prefix at all (plain `console.log` output) all land in `info`. No
/// level is invented from the stream or from body text past the prefix.
///
/// Bodies are stored verbatim (nothing strips ANSI escapes from either
/// stream); classification only skips leading ANSI CSI sequences so a
/// colorized level word still classifies.
fn classify_level(body: &str) -> &'static str {
    match parse_prefix_level(body) {
        Some("ERROR") => "error",
        Some("WARN") => "warn",
        _ => "info",
    }
}

/// The raw uppercase level embedded in a fleet line, if any. Handles the
/// optional ISO timestamp, the tracing `LEVEL target: msg` shape, and the
/// `cell_console` console-method word, which overrides the tracing level.
fn parse_prefix_level(body: &str) -> Option<&'static str> {
    let mut rest = skip_ansi_sequences(body.trim_start());
    let bytes = rest.as_bytes();
    if bytes.len() > 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[0..4].iter().all(u8::is_ascii_digit)
    {
        if let Some(end) = rest.find(char::is_whitespace) {
            rest = skip_ansi_sequences(rest[end..].trim_start());
        }
    }
    for word in ["TRACE", "DEBUG", "INFO", "WARN", "ERROR"] {
        let Some(after) = rest.strip_prefix(word) else {
            continue;
        };
        if !after.starts_with(char::is_whitespace) {
            continue;
        }
        let mut msg = after.trim_start();
        if let Some(idx) = msg.find(": ") {
            let (target, tail) = msg.split_at(idx);
            if !target.contains(char::is_whitespace) {
                msg = tail[2..].trim_start();
                if target == "cell_console" {
                    for console in ["ERROR", "WARN", "INFO", "LOG", "DEBUG"] {
                        if let Some(m) = msg.strip_prefix(console) {
                            if m.starts_with(char::is_whitespace) {
                                return Some(console);
                            }
                        }
                    }
                }
            }
        }
        return Some(word);
    }
    None
}

/// Drop leading ANSI CSI sequences (`ESC [ … <final byte>`) for
/// classification only; the stored body keeps them verbatim.
fn skip_ansi_sequences(rest: &str) -> &str {
    let mut rest = rest;
    while let Some(stripped) = rest.strip_prefix("\u{1b}[") {
        match stripped.find(|c: char| ('@'..='~').contains(&c)) {
            Some(end) => match stripped.get(end + 1..) {
                Some(tail) => rest = tail.trim_start(),
                None => break,
            },
            None => break,
        }
    }
    rest
}

/// `body` cut to [`MAX_LINE_BYTES`] bytes at a char boundary.
pub(crate) fn bound_line(body: &str) -> &str {
    if body.len() <= MAX_LINE_BYTES {
        return body;
    }
    let mut end = MAX_LINE_BYTES;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[..end]
}

/// Insert one drained batch in a single transaction on one connection —
/// never a connection (or transaction) per line. On failure nothing is
/// committed and the caller drops the batch: lines are never retried into
/// duplicates. Returns the number of lines inserted.
pub async fn insert_lines(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    lines: &[NewLogLine],
) -> anyhow::Result<usize> {
    if lines.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    // The durable `journal` byte totals ride the same transaction: a
    // batch that fails to commit counts nothing, and pruning this journal
    // later never un-counts a captured line. `body.len()` is the stored
    // line's UTF-8 byte count (after the same bound the INSERT applies).
    let mut hours: BTreeMap<String, i64> = BTreeMap::new();
    for line in lines {
        let body = bound_line(&line.body);
        sqlx::query(
            "INSERT INTO metrics.app_log_journal \
             (app_id, environment_id, ts_us, stream, level, body) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(app_id)
        .bind(environment_id)
        .bind(line.ts_us)
        .bind(line.stream.as_str())
        .bind(classify_level(body))
        .bind(body)
        .execute(&mut *tx)
        .await?;
        *hours
            .entry(super::metrics::log_hour_bucket(line.ts_us))
            .or_default() += body.len() as i64;
    }
    super::metrics::add_log_bytes(
        &mut tx,
        app_id,
        environment_id,
        super::metrics::LOG_BYTES_JOURNAL,
        &hours,
    )
    .await?;
    tx.commit().await?;
    Ok(lines.len())
}

/// One page of a scope's journal, oldest first within the page.
///
/// With `sinceSeq` the page is the next lines after the cursor. With
/// `beforeSeq` — or with neither cursor, a tail read — it is the newest
/// matching lines before the cursor (or overall), reversed back into
/// chronological order so every page reads oldest-to-newest.
pub async fn page(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    query: &LogQuery,
) -> anyhow::Result<Vec<LogEntry>> {
    query.validate()?;
    let mut qb = sqlx::QueryBuilder::<Sqlite>::new(
        "SELECT seq, ts_us, stream, body FROM metrics.app_log_journal \
         WHERE app_id = ",
    );
    qb.push_bind(app_id)
        .push(" AND environment_id = ")
        .push_bind(environment_id);
    // Hide Cello connection summaries before LIMIT: filtering the page
    // afterwards can return no cursor while later app lines still exist.
    qb.push(
        " AND instr(body, 'http_connection_failures') = 0 \
              AND instr(body, 'connection closed before message completed') = 0 \
              AND instr(body, 'read header from client') = 0",
    );
    if let Some(since) = query.since_seq {
        qb.push(" AND seq > ").push_bind(since);
    }
    if let Some(before) = query.before_seq {
        qb.push(" AND seq < ").push_bind(before);
    }
    if let Some(q) = &query.q {
        if !q.is_empty() {
            // instr+lower is a true (ASCII case-insensitive) substring
            // test, with no LIKE-pattern escaping to get wrong.
            qb.push(" AND instr(lower(body), lower(")
                .push_bind(q.as_str())
                .push(")) > 0");
        }
    }
    if let Some(stream) = query.stream {
        qb.push(" AND stream = ").push_bind(stream.as_str());
    }
    if let Some(level) = query.level {
        qb.push(" AND level = ").push_bind(level.as_str());
    }
    if let Some(from_ms) = query.from_ms {
        let from_us = from_ms
            .checked_mul(1_000)
            .ok_or_else(|| anyhow::anyhow!("fromMs out of range"))?;
        qb.push(" AND ts_us >= ").push_bind(from_us);
    }
    if let Some(to_ms) = query.to_ms {
        // Inclusive millisecond: everything before the next millisecond.
        let until_us = to_ms
            .checked_add(1)
            .and_then(|ms| ms.checked_mul(1_000))
            .unwrap_or(i64::MAX);
        qb.push(" AND ts_us < ").push_bind(until_us);
    }
    let since = query.since_seq.is_some();
    if since {
        qb.push(" ORDER BY seq ASC LIMIT ");
    } else {
        qb.push(" ORDER BY seq DESC LIMIT ");
    }
    qb.push_bind(LogQuery::limit_of(query.limit));
    let rows: Vec<(i64, i64, String, String)> = qb.build_query_as().fetch_all(pool).await?;
    let mut entries = Vec::with_capacity(rows.len());
    for (seq, ts_us, stream, body) in rows {
        entries.push(LogEntry {
            seq,
            ts_us,
            stream: LogStream::from_db(&stream)?,
            body,
        });
    }
    if !since {
        entries.reverse();
    }
    Ok(entries)
}

/// Bound one scope: drop lines older than `cutoff_us` (skipped when
/// `cutoff_us <= 0`) and all but the newest `keep` lines (skipped when
/// `keep <= 0`), mirroring `prune_app_logs`. The capture writer calls this
/// with a zero cutoff and [`KEEP_LINES_PER_SCOPE`] between retention
/// sweeps; a sweep passes a project's day cutoff. Returns rows deleted.
pub async fn prune_scope(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    cutoff_us: i64,
    keep: i64,
) -> anyhow::Result<u64> {
    let mut deleted: u64 = 0;
    if cutoff_us > 0 {
        deleted += sqlx::query(
            "DELETE FROM metrics.app_log_journal \
             WHERE app_id = ? AND environment_id = ? AND ts_us < ?",
        )
        .bind(app_id)
        .bind(environment_id)
        .bind(cutoff_us)
        .execute(pool)
        .await?
        .rows_affected();
    }
    if keep > 0 {
        // Delete through the first row outside the retained range. This is
        // an index range delete on (app_id, environment_id, seq) and a no-op while
        // the scope is at or under the cap.
        deleted += sqlx::query(
            "DELETE FROM metrics.app_log_journal \
             WHERE app_id = ? AND environment_id = ? AND seq <= \
               (SELECT seq FROM metrics.app_log_journal \
                WHERE app_id = ? AND environment_id = ? \
                ORDER BY seq DESC LIMIT 1 OFFSET ?)",
        )
        .bind(app_id)
        .bind(environment_id)
        .bind(app_id)
        .bind(environment_id)
        .bind(keep)
        .execute(pool)
        .await?
        .rows_affected();
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use sqlx::sqlite::{SqliteConnection, SqlitePoolOptions};

    use super::*;

    async fn test_pool() -> SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(|conn: &mut SqliteConnection, _| {
                Box::pin(async move {
                    crate::db::attach_metrics!(conn, ":memory:");
                    Ok::<_, sqlx::Error>(())
                })
            })
            .connect("sqlite::memory:")
            .await
            .expect("in-memory db")
    }

    fn line(ts_us: i64, stream: LogStream, body: &str) -> NewLogLine {
        NewLogLine {
            ts_us,
            stream,
            body: body.to_string(),
        }
    }

    fn bodies(entries: &[LogEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.body.as_str()).collect()
    }

    /// Five lines across both scopes and streams, seqs 1..=5 in order.
    async fn seed(pool: &SqlitePool) {
        insert_lines(
            pool,
            "app-a",
            "",
            &[
                line(
                    1_000_000,
                    LogStream::Stdout,
                    "2026-01-01T00:00:00.000Z INFO cello::x: boot",
                ),
                line(2_000_000, LogStream::Stderr, "ERROR cello::x: boom"),
                line(3_000_000, LogStream::Stdout, "plain line"),
                line(
                    4_000_999,
                    LogStream::Stdout,
                    "INFO cell_console: WARN careful",
                ),
                line(5_000_000, LogStream::Stderr, "tail line"),
            ],
        )
        .await
        .expect("insert");
        // A different project and a preview of it: neither may leak into
        // app-a's production journal.
        insert_lines(
            pool,
            "app-b",
            "",
            &[line(1_500_000, LogStream::Stdout, "other boot")],
        )
        .await
        .expect("insert other");
        insert_lines(
            pool,
            "app-a",
            "env-1",
            &[line(1_500_000, LogStream::Stdout, "preview boot")],
        )
        .await
        .expect("insert env");
    }

    #[tokio::test]
    async fn tail_and_cursors_page_without_duplicates_or_scope_leaks() {
        let pool = test_pool().await;
        seed(&pool).await;

        // Tail: newest page, chronological, production scope only.
        let got = page(&pool, "app-a", "", &LogQuery::default())
            .await
            .expect("page");
        assert_eq!(
            bodies(&got),
            [
                "2026-01-01T00:00:00.000Z INFO cello::x: boot",
                "ERROR cello::x: boom",
                "plain line",
                "INFO cell_console: WARN careful",
                "tail line",
            ]
        );
        let seqs: Vec<i64> = got.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, [1, 2, 3, 4, 5]);

        // since is exclusive and walks oldest first, one by one.
        let next = page(
            &pool,
            "app-a",
            "",
            &LogQuery {
                since_seq: Some(2),
                limit: Some(2),
                ..Default::default()
            },
        )
        .await
        .expect("page");
        assert_eq!(
            bodies(&next),
            ["plain line", "INFO cell_console: WARN careful"]
        );
        let after = page(
            &pool,
            "app-a",
            "",
            &LogQuery {
                since_seq: Some(4),
                ..Default::default()
            },
        )
        .await
        .expect("page");
        assert_eq!(bodies(&after), ["tail line"]);

        // before is exclusive: the newest limit below the cursor, in order.
        let prev = page(
            &pool,
            "app-a",
            "",
            &LogQuery {
                before_seq: Some(4),
                limit: Some(2),
                ..Default::default()
            },
        )
        .await
        .expect("page");
        assert_eq!(bodies(&prev), ["ERROR cello::x: boom", "plain line"]);

        // The other scopes see only their own lines.
        let other = page(&pool, "app-b", "", &LogQuery::default())
            .await
            .expect("page");
        assert_eq!(bodies(&other), ["other boot"]);
        let preview = page(&pool, "app-a", "env-1", &LogQuery::default())
            .await
            .expect("page");
        assert_eq!(bodies(&preview), ["preview boot"]);
    }

    #[tokio::test]
    async fn filters_by_stream_level_substring_and_inclusive_ms_window() {
        let pool = test_pool().await;
        seed(&pool).await;

        let stderr = page(
            &pool,
            "app-a",
            "",
            &LogQuery {
                stream: Some(LogStream::Stderr),
                ..Default::default()
            },
        )
        .await
        .expect("page");
        assert_eq!(bodies(&stderr), ["ERROR cello::x: boom", "tail line"]);

        // Level comes from the embedded prefix (the cell_console word for
        // the WARN line); info includes unprefixed lines on either stream.
        for (level, want) in [
            (LogLevel::Error, vec!["ERROR cello::x: boom"]),
            (LogLevel::Warn, vec!["INFO cell_console: WARN careful"]),
            (
                LogLevel::Info,
                vec![
                    "2026-01-01T00:00:00.000Z INFO cello::x: boot",
                    "plain line",
                    "tail line",
                ],
            ),
        ] {
            let got = page(
                &pool,
                "app-a",
                "",
                &LogQuery {
                    level: Some(level),
                    ..Default::default()
                },
            )
            .await
            .expect("page");
            assert_eq!(bodies(&got), want, "level {level:?}");
        }

        // Substring is case-insensitive.
        let q = page(
            &pool,
            "app-a",
            "",
            &LogQuery {
                q: Some("PLAIN".into()),
                ..Default::default()
            },
        )
        .await
        .expect("page");
        assert_eq!(bodies(&q), ["plain line"]);

        // fromMs/toMs are inclusive at millisecond grain: ts 4_000_999 is
        // inside toMs=4000, and 5_000_000 is outside it.
        let window = page(
            &pool,
            "app-a",
            "",
            &LogQuery {
                from_ms: Some(2_000),
                to_ms: Some(4_000),
                ..Default::default()
            },
        )
        .await
        .expect("page");
        assert_eq!(
            bodies(&window),
            [
                "ERROR cello::x: boom",
                "plain line",
                "INFO cell_console: WARN careful"
            ]
        );
        let first_ms = page(
            &pool,
            "app-a",
            "",
            &LogQuery {
                from_ms: Some(1_000),
                to_ms: Some(1_000),
                ..Default::default()
            },
        )
        .await
        .expect("page");
        assert_eq!(first_ms.len(), 1);
        assert_eq!(first_ms[0].ts_us, 1_000_000);
    }

    #[tokio::test]
    async fn validate_rejects_bad_queries() {
        let both = LogQuery {
            since_seq: Some(1),
            before_seq: Some(2),
            ..Default::default()
        };
        assert!(both.validate().is_err());
        for bad_limit in [0, 501] {
            let q = LogQuery {
                limit: Some(bad_limit),
                ..Default::default()
            };
            assert!(q.validate().is_err(), "limit {bad_limit}");
        }
        let long_q = LogQuery {
            q: Some("x".repeat(MAX_Q_CHARS + 1)),
            ..Default::default()
        };
        assert!(long_q.validate().is_err());
        let ok_q = LogQuery {
            q: Some("x".repeat(MAX_Q_CHARS)),
            ..Default::default()
        };
        assert!(ok_q.validate().is_ok());
        let inverted = LogQuery {
            from_ms: Some(2),
            to_ms: Some(1),
            ..Default::default()
        };
        assert!(inverted.validate().is_err());
        for bad in [
            LogQuery {
                since_seq: Some(-1),
                ..Default::default()
            },
            LogQuery {
                before_seq: Some(-5),
                ..Default::default()
            },
            LogQuery {
                from_ms: Some(i64::MAX),
                ..Default::default()
            },
            LogQuery {
                to_ms: Some(i64::MAX),
                ..Default::default()
            },
            LogQuery {
                to_ms: Some(i64::MAX / 1_000 + 1),
                ..Default::default()
            },
        ] {
            assert!(bad.validate().is_err(), "bad query {bad:?}");
        }
        assert!(LogQuery::default().validate().is_ok());

        // page refuses too, rather than serving a half-valid query.
        let pool = test_pool().await;
        assert!(page(&pool, "app-a", "", &both).await.is_err());
    }

    #[tokio::test]
    async fn prune_keeps_newest_seqs_stable_and_never_reuses_seq() {
        let pool = test_pool().await;
        seed(&pool).await;
        let deleted = prune_scope(&pool, "app-a", "", 0, 2).await.expect("prune");
        assert_eq!(deleted, 3);
        let got = page(&pool, "app-a", "", &LogQuery::default())
            .await
            .expect("page");
        let seqs: Vec<i64> = got.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, [4, 5], "survivors keep their original seqs");

        // AUTOINCREMENT: the next line continues past every pruned seq.
        insert_lines(
            &pool,
            "app-a",
            "",
            &[line(6_000_000, LogStream::Stdout, "after prune")],
        )
        .await
        .expect("insert");
        let got = page(
            &pool,
            "app-a",
            "",
            &LogQuery {
                since_seq: Some(5),
                ..Default::default()
            },
        )
        .await
        .expect("page");
        assert_eq!(bodies(&got), ["after prune"]);
        assert!(got[0].seq > 5);

        // Age prune drops by ts_us within the scope only.
        let deleted = prune_scope(&pool, "app-a", "", 5_000_000, 0)
            .await
            .expect("prune age");
        let got = page(&pool, "app-a", "", &LogQuery::default())
            .await
            .expect("page");
        assert_eq!(bodies(&got), ["tail line", "after prune"]);
        assert!(deleted >= 1);
    }

    #[test]
    fn entry_serializes_exactly_the_wire_fields() {
        let entry = LogEntry {
            seq: 7,
            ts_us: 1_234_567,
            stream: LogStream::Stderr,
            body: "boom".into(),
        };
        let value = serde_json::to_value(&entry).expect("json");
        assert_eq!(
            value,
            serde_json::json!({"seq": 7, "tsUs": 1234567, "stream": "stderr", "body": "boom"})
        );
    }

    #[test]
    fn level_classification_maps_below_warn_to_info() {
        assert_eq!(classify_level("ERROR cello::x: boom"), "error");
        assert_eq!(
            classify_level("2026-01-01T00:00:00.000Z WARN cello::x: careful"),
            "warn"
        );
        assert_eq!(
            classify_level("INFO cell_console: ERROR SyntaxError: x"),
            "error"
        );
        assert_eq!(classify_level("INFO cell_console: WARN careful"), "warn");
        assert_eq!(classify_level("INFO cell_console: hello"), "info");
        assert_eq!(classify_level("INFO cell_console: LOG hello"), "info");
        assert_eq!(classify_level("INFO cell_console: DEBUG hello"), "info");
        assert_eq!(classify_level("DEBUG cello::x: dbg"), "info");
        assert_eq!(classify_level("TRACE cello::x: trc"), "info");
        assert_eq!(classify_level("plain error happened"), "info");
        assert_eq!(classify_level("ERRORS are mentioned"), "info");
        assert_eq!(classify_level(""), "info");
        // ANSI color is skipped for classification (bodies stay verbatim).
        assert_eq!(classify_level("\u{1b}[31mERROR cello::x: boom"), "error");
    }

    #[tokio::test]
    async fn line_bodies_are_bounded_to_max_bytes() {
        let pool = test_pool().await;
        insert_lines(
            &pool,
            "app-a",
            "",
            &[line(
                1_000_000,
                LogStream::Stdout,
                &"x".repeat(MAX_LINE_BYTES + 100),
            )],
        )
        .await
        .expect("insert");
        let got = page(&pool, "app-a", "", &LogQuery::default())
            .await
            .expect("page");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].body.len(), MAX_LINE_BYTES);
    }
    /// Captured lines meter their stored UTF-8 bytes into the durable
    /// hourly aggregates in the insert transaction, per stream-agnostic
    /// project-hour, and pruning the journal afterwards never un-counts.
    #[tokio::test]
    async fn insert_lines_aggregates_utf8_bytes_beyond_prune() {
        let pool = test_pool().await;
        insert_lines(
            &pool,
            "app-a",
            "",
            &[
                line(1_000_000, LogStream::Stdout, "héllo✓"),
                line(2_000_000, LogStream::Stderr, "boom→"),
                // Next UTC hour: 3_601_000_000 µs = 01:00:01.
                line(3_601_000_000, LogStream::Stdout, "next"),
            ],
        )
        .await
        .expect("insert");
        insert_lines(
            &pool,
            "app-a",
            "env-1",
            &[line(1_500_000, LogStream::Stdout, "env")],
        )
        .await
        .expect("insert env");
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT bucket_hour, environment_id, bytes FROM metrics.app_log_bytes_hour \
             WHERE app_id = 'app-a' AND source = 'journal' \
             ORDER BY bucket_hour, environment_id",
        )
        .fetch_all(&pool)
        .await
        .expect("read aggregates");
        assert_eq!(
            rows,
            vec![
                // héllo✓ = 9 bytes, boom→ = 7 bytes (chars would say 6+5).
                ("1970-01-01T00:00:00Z".to_string(), String::new(), 16),
                ("1970-01-01T00:00:00Z".to_string(), "env-1".to_string(), 3),
                ("1970-01-01T01:00:00Z".to_string(), String::new(), 4),
            ]
        );
        // Pruning every journal line leaves the durable totals untouched.
        prune_scope(&pool, "app-a", "", 4_000_000_000, 0)
            .await
            .expect("prune by cutoff");
        prune_scope(&pool, "app-a", "env-1", 4_000_000_000, 0)
            .await
            .expect("prune env by cutoff");
        assert!(page(&pool, "app-a", "", &LogQuery::default())
            .await
            .expect("page")
            .is_empty());
        let after: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT bucket_hour, environment_id, bytes FROM metrics.app_log_bytes_hour \
             WHERE app_id = 'app-a' AND source = 'journal' \
             ORDER BY bucket_hour, environment_id",
        )
        .fetch_all(&pool)
        .await
        .expect("read aggregates after prune");
        assert_eq!(after, rows, "retention must not un-count metered bytes");
    }
}
