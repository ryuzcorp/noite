-- Unified Target/Deployment shape (stack spec §3.1–§3.2, §9.2): the Farol
-- replacement for the `deploy` + `app.last_deploy_sha` / `environment.*`
-- split. Applied after `schema.sql` (the `app` row it references must
-- exist first); idempotent, CREATE-only, no ALTERs/DROPs.
--
-- Parent integration: execute this file at boot after `schema.sql`
-- (e.g. `deployment_target::store::apply_schema(&pool)`), on both fresh
-- and existing installs. Fresh `SCHEMA_VERSION` bookkeeping stays in
-- `schema_version.rs`; this file never touches `user_version`.
--
-- `app.id` is the current project id. Table names avoid the existing
-- `deploy` table: nothing here reads or writes `deploy`,
-- `app.last_deploy_sha`, or any `environment.*` column.

-- One row per routable target: exactly one `production` row per app
-- (`source_ref = 'production'`) plus one `preview` row per
-- `(app_id, source_ref)`, enforced by the UNIQUE below. A PR attaches to
-- its branch's row; it never allocates a second one.
CREATE TABLE IF NOT EXISTS deployment_target (
  id TEXT PRIMARY KEY NOT NULL,
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  -- Canonical production ref, or the preview's branch ref
  -- (`refs/heads/<branch>`).
  source_ref TEXT NOT NULL,
  -- The SHA the target wants: advances on every new upstream observation.
  -- Distinct from `serving_sha`, which only moves on a guarded activation.
  desired_sha TEXT,
  -- Monotonic fence (§9.2): bumped on every `desired_sha` advance. Every
  -- async completion carries the generation it started under; a completion
  -- whose generation is behind `current_generation` is refused and must
  -- never publish a route.
  current_generation INTEGER NOT NULL DEFAULT 0,
  -- The SHA actually serving traffic (NULL = never routed: a first deploy
  -- whose migrations failed stays unrouted, never live).
  serving_sha TEXT,
  -- The `target_deployment` row that produced `serving_sha`. Plain TEXT
  -- (not a FK): the deployment row references the target, so a hard FK
  -- back would close a delete cycle.
  serving_deployment_id TEXT,
  -- Operator pin (§3.2 rollback/stop authority): while `pinned_sha` names
  -- the rejected tip, reconciliation must not redeploy that same SHA. Only
  -- a newly observed upstream SHA or an explicit resume clears it.
  pinned_sha TEXT,
  pinned_reason TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (app_id, source_ref),
  CHECK (kind IN ('production', 'preview')),
  CHECK (
    (kind = 'production' AND source_ref = 'production')
    OR (kind = 'preview' AND source_ref <> 'production' AND source_ref <> '')
  )
);

-- One immutable attempt to move a target toward `desired_sha`
-- (`target_id`, `generation`, `sha`, `intent`). The status vocabulary is
-- the closed `TargetDeployStatus` enum; only the guarded writers in
-- `deployment_target::store` change it, as `status IN (predecessors)`.
CREATE TABLE IF NOT EXISTS target_deployment (
  id TEXT PRIMARY KEY NOT NULL,
  target_id TEXT NOT NULL REFERENCES deployment_target(id) ON DELETE CASCADE,
  -- The target's `current_generation` at creation. Unique per target, so a
  -- stale completion cannot hide behind a re-used number.
  generation INTEGER NOT NULL,
  sha TEXT NOT NULL,
  -- Why the attempt exists (`deploy` | `rollback` | `resume`): set once at
  -- creation, never rewritten.
  intent TEXT NOT NULL DEFAULT 'deploy',
  status TEXT NOT NULL DEFAULT 'queued',
  -- The one-line reason a terminal row closed with. A terminal row is never
  -- written again.
  error TEXT,
  -- The v1 `deploy` row this attempt drives: the pipeline records the row it
  -- creates or continues, so the API log read serves exactly that row's text
  -- instead of borrowing a same-SHA row from another target or run. NULL
  -- until the driver (or the legacy pipeline under an adopted fence) starts
  -- the run; first writer wins.
  deploy_id TEXT,
  -- Opaque fingerprint of the exact effective config this attempt activated.
  -- Written only by the generation-checked activation, in the same UPDATE
  -- that flips the row to `serving`. NULL means the row never recorded one
  -- (legacy/unproven); the explicit no-config value is a non-NULL digest.
  activated_config_fingerprint TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (target_id, generation)
);

CREATE INDEX IF NOT EXISTS idx_target_deployment_target
  ON target_deployment(target_id, generation DESC);
CREATE INDEX IF NOT EXISTS idx_target_deployment_status
  ON target_deployment(target_id, status);
CREATE INDEX IF NOT EXISTS idx_target_deployment_deploy
  ON target_deployment(deploy_id);
-- The principal whose grant created one attempt (the contract's deployment
-- `actor`). One row per attempt, written once by the triggering mutation so
-- re-deploying the same SHA or coalescing onto a live attempt never rewrites
-- who started the earlier attempt.
CREATE TABLE IF NOT EXISTS deployment_actor (
  deployment_id TEXT PRIMARY KEY NOT NULL REFERENCES target_deployment(id) ON DELETE CASCADE,
  principal_id TEXT NOT NULL,
  created_at TEXT NOT NULL
);
-- Every attempt that ever served traffic (`try_activate` applied for it).
-- The attempt row itself cannot record this: its status moves on to
-- `superseded` when the next generation activates, and the list endpoint
-- must still tell a rollback candidate that served from one that never
-- did. Plain TEXT, not an FK, and `INSERT OR IGNORE` keeps a retried
-- activation idempotent. CREATE-only like the rest of this file.
CREATE TABLE IF NOT EXISTS deployment_served (
  deployment_id TEXT PRIMARY KEY NOT NULL,
  served_at TEXT NOT NULL
);
-- A diverted flip's route hold, persisted so a restart mid-divert cannot
-- lose it: the hold lives in memory (`edge_table::RouteHold`) during the
-- run, and this row lets the boot sweep re-hold the target and reactivate
-- the captured pins before the first tick rebuilds the edge table. One row
-- per held target (`app:<id>` / `env:<id>`); every release path deletes it,
-- so a row surviving to boot means the process died mid-divert. CREATE-only
-- like the rest of this file.
CREATE TABLE IF NOT EXISTS divert_hold (
  hold_key TEXT PRIMARY KEY NOT NULL,
  app_id TEXT NOT NULL,
  environment_id TEXT,
  -- The serving pins (`[[script, version], ...]`) plus the ingress primary
  -- the abort would reactivate, as JSON.
  pins_json TEXT NOT NULL,
  primary_script TEXT NOT NULL,
  created_at TEXT NOT NULL
);
-- One row per worker-side migration attempt the runner drove (`migatt_…`
-- minted in `drive_migration_protocol`, stored by the worker in its
-- `_void_migration_attempts` with our deployment id): lets a later deploy
-- prove a lock holder is dead (its deployment closed, no live token) before
-- releasing its D1-side lock. Written at drive time, never deleted.
-- CREATE-only like the rest of this file.
CREATE TABLE IF NOT EXISTS void_migration_attempt (
  attempt_id TEXT PRIMARY KEY NOT NULL,
  deployment_id TEXT NOT NULL,
  created_at TEXT NOT NULL
);
-- One row per (app, environment, sha) whose app migrations completed
-- successfully: a retry after a runner restart (or any later generation of
-- the same SHA) skips re-invoking the migration endpoints, so migrations
-- never run twice for one deploy. CREATE-only like the rest of this file.
CREATE TABLE IF NOT EXISTS target_migration_done (
  app_id TEXT NOT NULL,
  environment_id TEXT NOT NULL DEFAULT '',
  sha TEXT NOT NULL,
  deployment_id TEXT NOT NULL,
  completed_at TEXT NOT NULL,
  PRIMARY KEY (app_id, environment_id, sha)
);
