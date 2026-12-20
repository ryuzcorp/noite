-- Platform source webhook deliveries (at-least-once dedup log).
-- One row per seen `events[].dedupKey`; INSERT OR IGNORE is the dedup, and
-- `prune_deliveries` drops rows older than the replay window (bounded
-- retention). Idempotent CREATEs: applied at boot next to the other
-- per-request schemas.
CREATE TABLE IF NOT EXISTS source_webhook_delivery (
  dedup_key TEXT PRIMARY KEY NOT NULL,
  seen_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_source_webhook_delivery_seen
  ON source_webhook_delivery(seen_at);
