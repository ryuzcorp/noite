-- Hourly per-fleet counters: one row per
-- (app, environment, hour), rewritten from the tick's open hour instead of
-- accumulated, so a retried access-log line can never double count. The
-- percentiles are derived from `app_hour_lat` when the row is written, so a
-- dashboard read is one indexed scan of this table. Memory keeps the peak and
-- the exact (sum, count) pair — the mean is derived where it is read, so a
-- rewrite never has to re-weight a stored average.
CREATE TABLE IF NOT EXISTS metrics.app_hour (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  bucket_hour TEXT NOT NULL,
  requests INTEGER NOT NULL DEFAULT 0,
  errors INTEGER NOT NULL DEFAULT 0,
  p50_ms INTEGER NOT NULL DEFAULT 0,
  p95_ms INTEGER NOT NULL DEFAULT 0,
  mem_max_bytes INTEGER NOT NULL DEFAULT 0,
  mem_sum_bytes INTEGER NOT NULL DEFAULT 0,
  mem_samples INTEGER NOT NULL DEFAULT 0,
  last_request_us INTEGER NOT NULL DEFAULT 0,
  cpu_ms INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id, bucket_hour)
);
-- Sparse fleet failures only. UTC hours cannot answer a trailing-hour
-- query at e.g. 10:37; no path, visitor or request identity is retained.
CREATE TABLE IF NOT EXISTS metrics.app_5xx_minute (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  minute_us INTEGER NOT NULL,
  n INTEGER NOT NULL,
  PRIMARY KEY (app_id, environment_id, minute_us)
);
-- Fixed log-scale latency histogram behind the two percentiles: bucket 0 is
-- `< 1 ms`, bucket k is `[2^(k-1), 2^k)` ms, and the top bucket absorbs the
-- rest. One row per bucket actually hit bounds an hour to `LAT_BUCKETS` rows
-- and keeps the percentiles exact at the resolution the dashboard needs,
-- instead of keeping samples.
CREATE TABLE IF NOT EXISTS metrics.app_hour_lat (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  bucket_hour TEXT NOT NULL,
  bucket INTEGER NOT NULL,
  n INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id, bucket_hour, bucket)
);
-- Per-dimension request breakdown behind the Metrics tab's Analytics cards:
-- one row per (app, environment, hour, kind, value), where kind is
-- `browser`, `os`, `path` or `referrer`. Written in the access-log line's own
-- transaction alongside `app_hour`, so a line counts exactly once or not at
-- all. Values are already classified (a coarse browser/OS pair, the query-less
-- path, the host-only referrer), never raw user input. Path and referrer are
-- attacker-controlled, so each (app, environment, hour, kind) keeps at most
-- 50 distinct values — overflow counts under `(other)` instead.
CREATE TABLE IF NOT EXISTS metrics.app_hour_dim (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  bucket_hour TEXT NOT NULL,
  kind TEXT NOT NULL,
  value TEXT NOT NULL DEFAULT '',
  requests INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id, bucket_hour, kind, value)
);
-- DB-backed beacon intake budgets (direct ingress): one counter per
-- (subject, hour window). Subjects are `beacon-client:<app>:<hmac(ip)>`
-- (HMAC-SHA256 keyed by the instance master key, app id as associated
-- data; the per-app `_shared` fallback when no key is loaded or the
-- edge attested no client IP) and `beacon-app:<app>`; raw IPs never
-- reach this table. The metrics schema only ever creates, applied at
-- boot, so it needs no version bump.
CREATE TABLE IF NOT EXISTS metrics.beacon_budget (
  subject TEXT NOT NULL,
  window_start TEXT NOT NULL,
  count INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (subject, window_start)
);
CREATE INDEX IF NOT EXISTS metrics.idx_beacon_budget_window ON beacon_budget(window_start);
CREATE TABLE IF NOT EXISTS metrics.metric_watermark (
  slug TEXT PRIMARY KEY NOT NULL,
  after_us INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS metrics.app_log (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  ts_us INTEGER NOT NULL,
  body TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS metrics.idx_app_log_app_ts ON app_log(app_id, environment_id, ts_us);
CREATE TABLE IF NOT EXISTS metrics.metric_compaction (
  slug TEXT NOT NULL,
  hour TEXT NOT NULL,
  compacted_at TEXT NOT NULL,
  PRIMARY KEY (slug, hour)
);
CREATE TABLE IF NOT EXISTS metrics.metric_version (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  version INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id)
);
CREATE TABLE IF NOT EXISTS metrics.app_error_issue (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  fingerprint TEXT NOT NULL,
  kind TEXT NOT NULL,
  message TEXT NOT NULL,
  culprit TEXT NOT NULL DEFAULT '',
  handler TEXT NOT NULL DEFAULT '',
  source TEXT NOT NULL DEFAULT 'uncaught',
  count INTEGER NOT NULL DEFAULT 0,
  first_seen_us INTEGER NOT NULL,
  last_seen_us INTEGER NOT NULL,
  first_sha TEXT,
  last_sha TEXT,
  status TEXT NOT NULL DEFAULT 'open',
  regressed INTEGER NOT NULL DEFAULT 0,
  status_at_us INTEGER,
  PRIMARY KEY (app_id, environment_id, fingerprint)
);
CREATE INDEX IF NOT EXISTS metrics.idx_app_error_issue_app_last ON app_error_issue(app_id, environment_id, last_seen_us);
CREATE TABLE IF NOT EXISTS metrics.app_error_event (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  fingerprint TEXT NOT NULL,
  ts_us INTEGER NOT NULL,
  trace_id TEXT NOT NULL DEFAULT '',
  source TEXT NOT NULL DEFAULT 'uncaught',
  handler TEXT NOT NULL DEFAULT '',
  cell TEXT NOT NULL DEFAULT '',
  kind TEXT NOT NULL,
  message TEXT NOT NULL,
  context TEXT NOT NULL DEFAULT '',
  frames TEXT NOT NULL DEFAULT '[]',
  logs TEXT NOT NULL DEFAULT '[]',
  method TEXT NOT NULL DEFAULT '',
  path TEXT NOT NULL DEFAULT '',
  http_status INTEGER NOT NULL DEFAULT 0,
  browser TEXT NOT NULL DEFAULT '',
  os TEXT NOT NULL DEFAULT '',
  sha TEXT NOT NULL DEFAULT '',
  -- SDK extras (phase 2): the page URL with its query stripped, and the
  -- release/environment the SDK reported.
  url TEXT NOT NULL DEFAULT '',
  release TEXT NOT NULL DEFAULT '',
  environment TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS metrics.idx_app_error_event_issue_ts ON app_error_event(app_id, environment_id, fingerprint, ts_us);
CREATE TABLE IF NOT EXISTS metrics.app_error_hour (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  fingerprint TEXT NOT NULL,
  bucket_hour TEXT NOT NULL,
  n INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id, fingerprint, bucket_hour)
);
CREATE INDEX IF NOT EXISTS metrics.idx_app_error_hour_app_hour ON app_error_hour(app_id, environment_id, bucket_hour);

-- Persistent fleet stdout/stderr journal (db/log_journal.rs): one row per
-- captured fleet line, scoped by the ids the fleet spawned with ('' =
-- production). seq is AUTOINCREMENT so cursors stay monotone and survive
-- pruning; level is the level embedded in the line ('' when it has none).
CREATE TABLE IF NOT EXISTS metrics.app_log_journal (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  ts_us INTEGER NOT NULL,
  stream TEXT NOT NULL CHECK (stream IN ('stdout', 'stderr')),
  level TEXT NOT NULL DEFAULT '',
  body TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS metrics.idx_app_log_journal_scope_seq ON app_log_journal(app_id, environment_id, seq DESC);
CREATE INDEX IF NOT EXISTS metrics.idx_app_log_journal_ts ON app_log_journal(ts_us);
-- Durable per-(app, environment, hour, source) log byte aggregates behind
-- the usage feed's `log_bytes` (db::metrics, db::log_journal). Only byte
-- counts land here, never bodies: `otel` totals are recomputed for every
-- replaced ingest window (replay-safe) and `journal` totals accumulate
-- fleet stdout/stderr lines as they are captured, so pruning either raw
-- ring (24 h / 2,000 lines, project retention days) never un-counts a
-- line already metered. `log_bytes_backfill` marks the one-time boot
-- backfill of rows that predate this table. The metrics schema only ever
-- creates, so it needs no version bump.
CREATE TABLE IF NOT EXISTS metrics.app_log_bytes_hour (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  bucket_hour TEXT NOT NULL,
  source TEXT NOT NULL CHECK (source IN ('otel', 'journal')),
  bytes INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id, bucket_hour, source)
);
CREATE INDEX IF NOT EXISTS metrics.idx_app_log_bytes_hour_bucket ON app_log_bytes_hour(bucket_hour, app_id);
CREATE TABLE IF NOT EXISTS metrics.log_bytes_backfill (
  source TEXT PRIMARY KEY NOT NULL
);

-- Per-project traffic summary (db/traffic.rs): the additive tables behind
-- db::traffic::summary. Requests, 5xx and the latency histogram stay in
-- app_hour/app_hour_lat; these carry only what those counters cannot
-- answer. Written in the access-log line's own transaction:
--   traffic_hour_status  the 4xx split, one row per (app, environment, hour)
--   traffic_path_hour    top paths on normalized paths with per-path 5xx,
--                        <= 200 distinct paths per hour else `(other)`
--   traffic_pageview_hour  hourly pageview counts per dimension
--                        (total/page/referrer/utm_source/country/device/
--                        browser), <= 100 keys per (app, env, day, dim);
--                        `day` is the UTC epoch day of `bucket_hour`, kept
--                        so the daily cap and retention prune by day while
--                        reads window by the hour like requests.
--   traffic_visitor      distinct-visitor hashes: HMAC-SHA256 keyed by the
--                        instance master key over (app, environment, day,
--                        verified client_ip) — irreversible, unlinkable
--                        across projects/days; raw IPs never stored.
--                        scope 'request' (Summary.visitors) and 'pageview'
--                        (per dim/key). day is the UTC epoch day;
--                        last_seen_hour is the latest bucket_hour the hash
--                        was served in that day (MAX on conflict), so a
--                        window read clips the boundary day by
--                        last_seen_hour instead of counting its whole day.
--   traffic_visitor_counter  maintained distinct counts per visitor cell
--                        plus scope '__total__' for the whole day, so cap
--                        checks are PK probes, never COUNT(*) scans; the
--                        day total bounds every cell combined. Whole days
--                        inside a read window sum these counters; only the
--                        boundary day is scanned by last_seen_hour.
CREATE TABLE IF NOT EXISTS metrics.traffic_hour_status (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  bucket_hour TEXT NOT NULL,
  s4xx INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id, bucket_hour)
);
CREATE TABLE IF NOT EXISTS metrics.traffic_path_hour (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  bucket_hour TEXT NOT NULL,
  path TEXT NOT NULL DEFAULT '',
  requests INTEGER NOT NULL DEFAULT 0,
  s5xx INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id, bucket_hour, path)
);
CREATE TABLE IF NOT EXISTS metrics.traffic_pageview_hour (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  day INTEGER NOT NULL,
  bucket_hour TEXT NOT NULL,
  dim TEXT NOT NULL,
  key TEXT NOT NULL DEFAULT '',
  pageviews INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id, bucket_hour, dim, key)
);
CREATE INDEX IF NOT EXISTS metrics.idx_traffic_pageview_hour_day_dim ON traffic_pageview_hour(app_id, environment_id, day, dim, key);
CREATE TABLE IF NOT EXISTS metrics.traffic_visitor (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  day INTEGER NOT NULL,
  scope TEXT NOT NULL,
  dim TEXT NOT NULL DEFAULT '',
  key TEXT NOT NULL DEFAULT '',
  visitor_hash TEXT NOT NULL,
  last_seen_hour TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (app_id, environment_id, day, scope, dim, key, visitor_hash)
);
CREATE TABLE IF NOT EXISTS metrics.traffic_visitor_counter (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  day INTEGER NOT NULL,
  scope TEXT NOT NULL,
  dim TEXT NOT NULL DEFAULT '',
  key TEXT NOT NULL DEFAULT '',
  n INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id, day, scope, dim, key)
);

-- Void visit analytics (db/traffic_visit.rs): one aggregated cell per
-- (app, environment, hour, host, path, kind, traffic, bot label/group,
-- referrer, country, device, browser, user agent) so the stock `void` CLI's
-- visit report and `--by path|ua` breakdown read exact counts scoped by
-- host/path/traffic. Only production rows (environment_id = '') are written,
-- but the table is keyed like the rest of telemetry so deletes/prunes cover
-- it. Bounded cardinality per (app, environment, UTC hour), matching the
-- hourly breakdown caps elsewhere (so a flood in one hour cannot exhaust a
-- whole day's budget):
--   * traffic_visit_key keeps at most 100 distinct values for each of
--     host, path, referrer and user_agent; later values fold to `(other)`;
--   * at most 500 distinct cells per hour; later views fold into one coarse
--     `(other)` cell per (kind, traffic) for that hour;
--   * bot labels come from the curated parser table, countries are 2-letter
--     codes, device/browser are fixed labels.
-- Worst-case storage is <= 100*4 key rows + 500*24 = 12k cell rows per app/day,
-- each cell bounded by the 512-byte path/UA caps.
-- The raw user agent is stored truncated to 512 bytes (Void's own cap).
CREATE TABLE IF NOT EXISTS metrics.traffic_visit_hour (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  day INTEGER NOT NULL,
  bucket_hour TEXT NOT NULL,
  host TEXT NOT NULL DEFAULT '',
  path TEXT NOT NULL DEFAULT '',
  kind TEXT NOT NULL DEFAULT 'document',
  traffic TEXT NOT NULL DEFAULT 'human',
  bot_label TEXT NOT NULL DEFAULT '',
  bot_group TEXT NOT NULL DEFAULT '',
  referrer TEXT NOT NULL DEFAULT '',
  country TEXT NOT NULL DEFAULT '',
  device TEXT NOT NULL DEFAULT '',
  browser TEXT NOT NULL DEFAULT '',
  user_agent TEXT NOT NULL DEFAULT '',
  views INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, environment_id, bucket_hour, host, path, kind, traffic,
               bot_label, bot_group, referrer, country, device, browser, user_agent)
);
CREATE INDEX IF NOT EXISTS metrics.idx_traffic_visit_hour_day
  ON traffic_visit_hour(app_id, environment_id, day);
CREATE TABLE IF NOT EXISTS metrics.traffic_visit_key (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  bucket_hour TEXT NOT NULL,
  dim TEXT NOT NULL,
  key TEXT NOT NULL,
  PRIMARY KEY (app_id, environment_id, bucket_hour, dim, key)
);