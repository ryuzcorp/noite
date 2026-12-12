// Runtime fleet logs.
//
// Fleets previously inherited the runner's stdout (Stdio::inherit), so their
// output was lost. We now capture each Cello's stdout+stderr into an
// in-memory ring buffer (per slug) and expose it via /v1/apps/{id}/logs.
// In-memory and bounded — a runner restart clears the buffer (unlike the
// persisted metrics watermark), so logs are recent activity only.
//
// Fleet lines also persist: the supervisor binds a [`Journal`] per spawn
// from the fleet's owned identity (`app_id`, `env_id` — never a slug
// lookup) and [`spawn_reader`] hands every line to its writer task with
// the stream it arrived on and the actual capture time. The writer
// batches inserts off the readers' path (see `db::log_journal`), so the
// database is never on a pipe drain: a full channel drops journal copies
// lines-side instead of blocking the child, and the ring always gets its
// line either way.
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::SqlitePool;
use tokio::io::AsyncBufReadExt;
use tokio::sync::{mpsc, Mutex};

use crate::db::log_journal::{self, LogStream, NewLogLine};

pub type LogState = Arc<Mutex<HashMap<String, VecDeque<String>>>>;

const MAX_LINES: usize = 500;

/// Journal channel bound: at most this many captured lines wait for the
/// writer. Chatter past it loses its persistent copy, never the ring line
/// and never drain speed.
const JOURNAL_CHANNEL: usize = 1_024;
/// Lines per insert transaction (one connection per batch, not per line).
const JOURNAL_BATCH: usize = 128;
/// Writer-side prune cadence, in inserted lines: keeps the per-scope line
/// cap bounded between retention sweeps without a delete per batch.
const JOURNAL_PRUNE_EVERY: usize = 512;

/// Per-scope purge gate: one `Mutex<bool>` that is both the writer lock
/// and the cancelled flag. A writer holds it across check + insert +
/// prune for every batch, so there is no check-vs-capture race: either
/// the batch lands first (and the purge's row delete, ordered after the
/// tombstone below, removes it), or the tombstone sets `cancelled`
/// first and every later batch drops — no async writer can recreate
/// journal rows after its app/environment was deleted.
struct ScopeGate {
    cancelled: Mutex<bool>,
}

type JournalGates = HashMap<(String, String), Arc<ScopeGate>>;
static JOURNAL_GATES: LazyLock<std::sync::Mutex<JournalGates>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn gate_for(app_id: &str, environment_id: &str) -> Arc<ScopeGate> {
    let mut gates = JOURNAL_GATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    gates
        .entry((app_id.to_string(), environment_id.to_string()))
        .or_insert_with(|| {
            Arc::new(ScopeGate {
                cancelled: Mutex::new(false),
            })
        })
        .clone()
}

async fn tombstone_gate(gate: &ScopeGate) {
    *gate.cancelled.lock().await = true;
}

/// Cancel every journal writer for one scope: their next batch is
/// dropped and the writer exits. Await it before deleting the scope's
/// journal rows, so the delete cannot race a late insert back into
/// existence.
///
/// Precondition — the caller must already have: (1) marked the scope's
/// teardown, so every spawn path refuses new fleets for it; (2) stopped
/// the fleet and waited for in-flight spawns (`wait_for_inflight_spawns`)
/// to finish; and (3) ensured no new spawn for the scope can start
/// until the purge completes. The existing purge/teardown paths enforce
/// all three before deleting rows; tombstoning outside that ordering
/// would let a fresh spawn mint a new, uncancelled gate.
pub async fn tombstone_scope(app_id: &str, environment_id: &str) {
    let key = (app_id.to_string(), environment_id.to_string());
    let gate = JOURNAL_GATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some(gate) = gate {
        // Keep the gate discoverable if the teardown future is cancelled
        // while a writer holds the lock. A retry must fence that writer too.
        tombstone_gate(&gate).await;
        JOURNAL_GATES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
    }
}

/// [`tombstone_scope`] for every environment of one app (app delete):
/// production plus each preview scope that has a live writer.
pub async fn tombstone_app(app_id: &str) {
    let gates: Vec<_> = JOURNAL_GATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|((app, _), _)| app == app_id)
        .map(|(_, gate)| Arc::clone(gate))
        .collect();
    for gate in gates {
        tombstone_gate(&gate).await;
    }
    JOURNAL_GATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|(app, _), _| app != app_id);
}

pub fn new_state() -> LogState {
    Arc::new(Mutex::new(HashMap::new()))
}

pub async fn append(state: &LogState, slug: &str, line: String) {
    let mut map = state.lock().await;
    let buf = map.entry(slug.to_string()).or_default();
    // A ring: `Vec::remove(0)` shifted the whole buffer per line, which a
    // chatty fleet made quadratic under the tick's ingest.
    if buf.len() >= MAX_LINES {
        buf.pop_front();
    }
    buf.push_back(line);
}

/// Most recent `limit` lines for a fleet (chronological order).
pub async fn tail(state: &LogState, slug: &str, limit: usize) -> Vec<String> {
    let map = state.lock().await;
    let buf = map.get(slug).cloned().unwrap_or_default();
    let skip = buf.len().saturating_sub(limit);
    buf.into_iter().skip(skip).collect()
}

/// Drop the in-memory ring for a slug (app delete / purge).
pub async fn clear(state: &LogState, slug: &str) {
    state.lock().await.remove(slug);
}

/// Actual capture time as epoch microseconds, stamped by the reader when
/// the line arrives — never a reconstructed or second-hand clock.
pub fn now_epoch_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// The persistent half of one fleet spawn. Cloned per stream reader; the
/// writer task ends when the last clone drops (both pipes at EOF).
#[derive(Clone)]
pub struct Journal {
    tx: mpsc::Sender<NewLogLine>,
    /// Lines offered past a full channel or a stopped writer. Counted
    /// here, reported once by the writer at exit — never logged per line,
    /// so a flooding fleet cannot turn drops into unbounded log spam.
    dropped: Arc<AtomicU64>,
}

impl Journal {
    /// Offer one line to the writer without ever waiting: full channel
    /// drops the persistent copy (counted in aggregate, see `dropped`;
    /// the ring still carries the line).
    fn try_record(&self, ts_us: i64, stream: LogStream, body: String) {
        let line = NewLogLine {
            ts_us,
            stream,
            body,
        };
        if self.tx.try_send(line).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Start the journal writer for one fleet spawn, scoped by the ids the
/// fleet itself carries (`environment_id` is `''` for production). One
/// writer per spawn: batches and retention prunes stay scoped and bounded
/// even if a stale spawn overlaps a respawn.
pub fn spawn_journal(pool: SqlitePool, app_id: String, environment_id: String) -> Journal {
    let gate = gate_for(&app_id, &environment_id);
    let dropped = Arc::new(AtomicU64::new(0));
    let (tx, rx) = mpsc::channel(JOURNAL_CHANNEL);
    tokio::spawn(run_journal(
        pool,
        app_id,
        environment_id,
        rx,
        gate,
        dropped.clone(),
    ));
    Journal { tx, dropped }
}

async fn run_journal(
    pool: SqlitePool,
    app_id: String,
    environment_id: String,
    mut rx: mpsc::Receiver<NewLogLine>,
    gate: Arc<ScopeGate>,
    dropped: Arc<AtomicU64>,
) {
    let mut since_prune: usize = 0;
    while let Some(first) = rx.recv().await {
        let mut batch = Vec::with_capacity(JOURNAL_BATCH);
        batch.push(first);
        // Drain what is already queued so a chatty fleet fills batches
        // instead of paying a transaction per line; never wait for more.
        while batch.len() < JOURNAL_BATCH {
            match rx.try_recv() {
                Ok(line) => batch.push(line),
                Err(_) => break,
            }
        }
        // Held across check + insert + prune: either this batch lands
        // before a tombstone sets the flag (and the purge's delete,
        // ordered after the tombstone, removes it), or the flag is set
        // and the batch drops — never both.
        let cancelled = gate.cancelled.lock().await;
        if *cancelled {
            return;
        }
        match log_journal::insert_lines(&pool, &app_id, &environment_id, &batch).await {
            Ok(inserted) => {
                since_prune += inserted;
                if since_prune >= JOURNAL_PRUNE_EVERY {
                    since_prune = 0;
                    // Line cap only (cutoff 0 = no age prune): the
                    // retention sweep owns per-project ages.
                    if let Err(e) = log_journal::prune_scope(
                        &pool,
                        &app_id,
                        &environment_id,
                        0,
                        log_journal::KEEP_LINES_PER_SCOPE,
                    )
                    .await
                    {
                        tracing::warn!(app_id = %app_id, error = ?e, "fleet log journal prune failed");
                    }
                }
            }
            Err(e) => {
                // The batch is gone, not queued for retry: a later line
                // must never be persisted twice under a fresh seq.
                tracing::warn!(app_id = %app_id, error = ?e, "fleet log journal insert failed; dropping batch");
            }
        }
    }
    let dropped_lines = dropped.load(Ordering::Relaxed);
    if dropped_lines > 0 {
        tracing::warn!(app_id = %app_id, environment_id = %environment_id, dropped_lines, "fleet log journal dropped lines (channel full or writer stopped)");
    }
    // Writer end: prune even when this spawn never reached the cadence,
    // so a scope repeatedly restarted with <512 lines per spawn cannot
    // bypass the per-scope cap forever. Skipped when tombstoned (the
    // purge owns the delete); serialized on the same gate lock.
    let cancelled = gate.cancelled.lock().await;
    if !*cancelled {
        if let Err(e) = log_journal::prune_scope(
            &pool,
            &app_id,
            &environment_id,
            0,
            log_journal::KEEP_LINES_PER_SCOPE,
        )
        .await
        {
            tracing::warn!(app_id = %app_id, error = ?e, "fleet log journal prune failed");
        }
    }
}

/// One reader task for one piped fleet stream: every line goes to the
/// ring under `slug` (the existing /v1 tail contract, streams merged) and
/// to the journal on its own stream. The journal offer is non-blocking,
/// so the only awaits on this path are the next chunk and the ring lock —
/// the pipe never waits on the database.
///
/// Draining is bounded byte-chunk work (`fill_buf`/`consume`), never
/// `BufReader::lines`: the per-line byte buffer is capped at
/// `MAX_LINE_BYTES`, overlong lines are drained and discarded past the
/// cap (the truncated prefix still emits at the newline), invalid UTF-8
/// is decoded lossily without losing the following line, and a final
/// line without a trailing newline emits at EOF.
pub fn spawn_reader<R>(pipe: R, state: LogState, slug: String, journal: Journal, stream: LogStream)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut pipe = tokio::io::BufReader::with_capacity(8 * 1024, pipe);
        let mut buf: Vec<u8> = Vec::with_capacity(log_journal::MAX_LINE_BYTES);
        let mut line_open = false;
        let mut overflowed = false;
        let mut truncated_lines: u64 = 0;
        'read: loop {
            let mut completed: Vec<Vec<u8>> = Vec::new();
            let chunk_len = {
                let chunk = match pipe.fill_buf().await {
                    Ok(chunk) => chunk,
                    Err(_) => break 'read,
                };
                if chunk.is_empty() {
                    break 'read;
                }
                let mut start = 0;
                while start < chunk.len() {
                    match chunk[start..].iter().position(|b| *b == b'\n') {
                        Some(pos) => {
                            append_capped(&mut buf, &chunk[start..start + pos], &mut overflowed);
                            completed.push(std::mem::take(&mut buf));
                            if overflowed {
                                truncated_lines += 1;
                                overflowed = false;
                            }
                            line_open = false;
                            start += pos + 1;
                        }
                        None => {
                            append_capped(&mut buf, &chunk[start..], &mut overflowed);
                            line_open = true;
                            start = chunk.len();
                        }
                    }
                }
                chunk.len()
            };
            pipe.consume(chunk_len);
            for raw in completed {
                emit_line(&state, &slug, &journal, stream, raw).await;
            }
        }
        if line_open {
            if overflowed {
                truncated_lines += 1;
            }
            emit_line(&state, &slug, &journal, stream, buf).await;
        }
        if truncated_lines > 0 {
            tracing::warn!(fleet = %slug, stream = %stream.as_str(), truncated_lines, "fleet log lines truncated to the byte bound");
        }
    });
}

/// Append `segment` to the current line's byte buffer, capping at
/// `MAX_LINE_BYTES`; bytes past the cap are drained and discarded.
fn append_capped(buf: &mut Vec<u8>, segment: &[u8], overflowed: &mut bool) {
    let room = log_journal::MAX_LINE_BYTES.saturating_sub(buf.len());
    let take = room.min(segment.len());
    buf.extend_from_slice(&segment[..take]);
    if take < segment.len() {
        *overflowed = true;
    }
}

/// Emit one completed line: lossy UTF-8 (a bad byte becomes U+FFFD; the
/// following line is already a separate chunk segment and unaffected),
/// byte-bound enforced on the decoded text, then ring + journal.
async fn emit_line(
    state: &LogState,
    slug: &str,
    journal: &Journal,
    stream: LogStream,
    mut raw: Vec<u8>,
) {
    if raw.last() == Some(&b'\r') {
        raw.pop();
    }
    let mut text = String::from_utf8_lossy(&raw).into_owned();
    if text.len() > log_journal::MAX_LINE_BYTES {
        let bounded = log_journal::bound_line(&text).len();
        text.truncate(bounded);
    }
    let ts_us = now_epoch_us();
    journal.try_record(ts_us, stream, text.clone());
    append(state, slug, text).await;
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

    fn journal_line(body: &str) -> NewLogLine {
        NewLogLine {
            ts_us: 1_000_000,
            stream: LogStream::Stdout,
            body: body.to_string(),
        }
    }

    /// Run one writer to completion over `lines` and return its rows.
    /// Awaiting the writer handle makes both outcomes deterministic:
    /// no polling, no sleeps.
    async fn drain(
        pool: &SqlitePool,
        app_id: &str,
        gate: Arc<ScopeGate>,
        lines: Vec<NewLogLine>,
    ) -> Vec<crate::db::log_journal::LogEntry> {
        let (tx, rx) = mpsc::channel(8);
        let writer = tokio::spawn(run_journal(
            pool.clone(),
            app_id.to_string(),
            String::new(),
            rx,
            gate,
            Arc::new(AtomicU64::new(0)),
        ));
        for line in lines {
            tx.send(line).await.expect("send");
        }
        drop(tx);
        writer.await.expect("writer");
        crate::db::log_journal::page(
            pool,
            app_id,
            "",
            &crate::db::log_journal::LogQuery::default(),
        )
        .await
        .expect("page")
    }

    #[tokio::test]
    async fn writer_persists_lines_for_a_live_scope() {
        let pool = test_pool().await;
        let gate = gate_for("writer-live", "");
        let got = drain(&pool, "writer-live", gate, vec![journal_line("hello")]).await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].body, "hello");
        assert_eq!(got[0].stream, LogStream::Stdout);
    }

    #[tokio::test]
    async fn tombstoned_writer_persists_nothing_after_purge() {
        let pool = test_pool().await;
        let gate = gate_for("writer-dead", "");
        // The purge tombstones first (sets cancelled under the gate
        // lock), then would delete the scope's rows. A writer still
        // draining its channel afterwards must not recreate them.
        tombstone_scope("writer-dead", "").await;
        assert!(*gate.cancelled.lock().await);
        let got = drain(&pool, "writer-dead", gate, vec![journal_line("too late")]).await;
        assert!(got.is_empty(), "late writer recreated purged rows");
    }
    #[tokio::test]
    async fn writer_end_prune_enforces_cap_below_cadence() {
        let pool = test_pool().await;
        // Seed past the cap directly, then run a one-line writer (far
        // below the 512-line prune cadence) to completion: the
        // writer-end prune must still bring the scope back to the cap.
        let many: Vec<NewLogLine> = (0..2_005).map(|_| journal_line("seed")).collect();
        log_journal::insert_lines(&pool, "writer-cap", "", &many)
            .await
            .expect("seed");
        let gate = gate_for("writer-cap", "");
        drain(&pool, "writer-cap", gate, vec![journal_line("last")]).await;
        let got = log_journal::page(
            &pool,
            "writer-cap",
            "",
            &log_journal::LogQuery {
                since_seq: Some(0),
                limit: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("page");
        // 2,005 seeded + 1 written = 2,006 rows; newest 2,000 kept.
        assert_eq!(got[0].seq, 7);
    }

    /// Feed `bytes` through a real `spawn_reader` (duplex pipe) into a
    /// writer, then await the writer: it only finishes after the reader
    /// hit EOF and dropped its journal handle, so this is deterministic.
    async fn drain_reader(
        pool: &SqlitePool,
        app_id: &str,
        bytes: &[u8],
    ) -> Vec<crate::db::log_journal::LogEntry> {
        use tokio::io::AsyncWriteExt;
        let (tx, rx) = mpsc::channel(64);
        let dropped = Arc::new(AtomicU64::new(0));
        let writer = tokio::spawn(run_journal(
            pool.clone(),
            app_id.to_string(),
            String::new(),
            rx,
            gate_for(app_id, ""),
            dropped.clone(),
        ));
        let journal = Journal {
            tx: tx.clone(),
            dropped,
        };
        let (mut write, read) = tokio::io::duplex(8192);
        spawn_reader(
            read,
            new_state(),
            app_id.to_string(),
            journal,
            LogStream::Stdout,
        );
        write.write_all(bytes).await.expect("write");
        write.shutdown().await.expect("shutdown");
        drop(tx);
        writer.await.expect("writer");
        crate::db::log_journal::page(
            pool,
            app_id,
            "",
            &crate::db::log_journal::LogQuery::default(),
        )
        .await
        .expect("page")
    }

    #[tokio::test]
    async fn reader_drains_overlong_line_and_keeps_next() {
        let pool = test_pool().await;
        let mut bytes = vec![b'x'; log_journal::MAX_LINE_BYTES + 100];
        bytes.push(b'\n');
        bytes.extend_from_slice(b"next line\n");
        let got = drain_reader(&pool, "reader-overlong", &bytes).await;
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].body.len(), log_journal::MAX_LINE_BYTES);
        assert_eq!(got[1].body, "next line");
    }

    #[tokio::test]
    async fn reader_invalid_utf8_is_lossy_and_next_line_survives() {
        let pool = test_pool().await;
        let got = drain_reader(&pool, "reader-utf8", b"bad \xff\xfe bytes\nclean next\n").await;
        assert_eq!(got.len(), 2);
        assert!(
            got[0].body.contains('\u{fffd}'),
            "lossy decode: {:?}",
            got[0].body
        );
        assert_eq!(got[1].body, "clean next");
    }

    #[tokio::test]
    async fn reader_emits_eof_partial_without_newline() {
        let pool = test_pool().await;
        let got = drain_reader(&pool, "reader-eof", b"partial tail").await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].body, "partial tail");
        let empty = drain_reader(&pool, "reader-empty", b"").await;
        assert!(empty.is_empty());
        let one = drain_reader(&pool, "reader-one", b"one\n").await;
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].body, "one");
    }
}
