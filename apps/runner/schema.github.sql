-- GitHub App webhook delivery log (stack spec §6.1): durable dedup + pending
-- reconciliation signal. Applied alongside `schema.sql` at boot (parent owns
-- the wiring); idempotent, CREATEs only, never ALTERs or DROPs.
--
-- One row per accepted `X-GitHub-Delivery`. The primary key is the dedup:
-- `INSERT OR IGNORE` makes redelivery atomic, so duplicate or reordered
-- webhooks collapse to one row and can never multiply reconcile work.
--
-- Pending work is `reconciled_at IS NULL` — the durable signal. It survives
-- crashes (the reconciler drains it on boot after requeueing stale claims),
-- so the in-memory wake is best-effort only and losing one is never a lost
-- webhook. Only immutable reconcile hints are stored (`installation_id`,
-- `repository_id` locate the project binding); a push SHA from the webhook
-- body is never trusted and therefore never stored here.
CREATE TABLE IF NOT EXISTS github_delivery (
  delivery_id TEXT PRIMARY KEY NOT NULL,
  event TEXT NOT NULL DEFAULT '',
  installation_id INTEGER,
  repository_id INTEGER,
  received_at TEXT NOT NULL,
  -- Claim flag for the reconciler batch protocol: `claim_pending` flips a
  -- batch to 1 atomically (`UPDATE ... RETURNING`), `mark_reconciled`
  -- stamps `reconciled_at`, and boot calls `requeue_claims` to reset rows
  -- orphaned by a crash between claim and mark.
  claimed INTEGER NOT NULL DEFAULT 0,
  reconciled_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_github_delivery_pending
  ON github_delivery(reconciled_at, claimed, received_at);
