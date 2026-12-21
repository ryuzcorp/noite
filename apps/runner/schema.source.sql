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
-- One-shot legacy migration: one row per project that ever held legacy S3
-- tip bundles (`git/<slug>/MANIFEST.json`). The importer writes it; the git
-- routes refuse every non-`verified` row; `admin source purge-legacy`
-- deletes the legacy prefixes only when every row is `verified`. Idempotent
-- CREATEs: applied at boot next to the delivery schema above.
CREATE TABLE IF NOT EXISTS source_import (
  app_id TEXT PRIMARY KEY NOT NULL,
  slug TEXT NOT NULL,
  state TEXT NOT NULL,
  detail TEXT NOT NULL DEFAULT '',
  updated_at TEXT NOT NULL
);
