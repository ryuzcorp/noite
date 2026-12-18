-- GitHub reconcile state (stack spec §6.1): project bindings plus per-project
-- sync observations. Applied after `schema.sql` (bindings reference the
-- `app` row) alongside `schema.targets.sql` and `schema.github.sql`;
-- idempotent, CREATEs only, never ALTERs or DROPs.
--
-- Bindings are written by the GitHub App attach flow (owner step) and read
-- by the reconciler; deliveries only carry these ids as hints, never as
-- authority. The sync row is the reconciler's own status surface
-- (`last_observed_at`, `mirror_lag_s`, blocking error).

-- One binding per project: the customer-owned App installation and the
-- repository it may advance. A project with no row is simply not observed.
CREATE TABLE IF NOT EXISTS github_project_binding (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  installation_id INTEGER NOT NULL,
  repository_id INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- One status row per bound project, written by the reconciler only:
-- when the tip was last observed through the API, what it was, how far
-- behind the mirror is while deliveries wait, and the blocking error when
-- the loop is parked (missing App credentials, unreachable API).
CREATE TABLE IF NOT EXISTS github_sync_state (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  last_observed_at TEXT,
  last_tip_sha TEXT,
  mirror_lag_s INTEGER NOT NULL DEFAULT 0,
  blocking_error TEXT,
  updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_github_binding_repo
  ON github_project_binding(installation_id, repository_id);

-- PR metadata attached to one branch target: which PR last touched the
-- branch, at what head, and which comment carries the sticky status.
-- Written on PR open/synchronize (API-resolved tip only), detached on PR
-- close; the target row itself is never deleted here, so a pinned or
-- explicitly configured branch preview survives its PR.
CREATE TABLE IF NOT EXISTS github_pr (
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  branch TEXT NOT NULL,
  pr_number INTEGER NOT NULL,
  head_sha TEXT,
  comment_id INTEGER,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (app_id, branch)
);
