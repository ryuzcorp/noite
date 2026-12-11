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
