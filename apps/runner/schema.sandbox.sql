-- Farol project sandboxes (stack spec §8.2): opt-in, commit-bound container
-- workspaces. Separate from the Void in-fleet `getSandbox()` plane (which
-- keeps its own tables) and from preview/production fleets: a sandbox is
-- never a deploy check and can never promote a commit.
--
-- Applied idempotently by `host::sandbox_mgr::ensure_schema` (CREATE TABLE
-- IF NOT EXISTS), the same posture as `schema.sql`; there is no migration
-- from anything else because this table family is new in v2.2.
--
-- Project opt-in lives in the existing `instance_setting` kv table under
-- `farol_sandbox_optin:<project_id>` (`sandbox_mgr::project_opt_in`), so
-- this file stays exactly the two tables below.

-- One row per workspace. `status` is the closed lifecycle in
-- `host::sandbox_mgr::SandboxStatus`, written only by its guarded writer
-- (`Applied`/`Refused`); `generation` fences stale async completions (a
-- completion carrying an older generation is refused, never applied).
CREATE TABLE IF NOT EXISTS sandbox (
  id TEXT PRIMARY KEY NOT NULL,
  project_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  -- Pinned 40 or 64 hex SHAs, never a branch: the checkout the workspace
  -- was opened at.
  sha TEXT NOT NULL,
  -- Digest-pinned image (`name@sha256:<64 hex>`) from the instance
  -- allowlist (`FarolSandboxPolicy::allowed_images`).
  image TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'opening' CHECK (status IN ('opening','active','closing','closed','expired')),
  generation INTEGER NOT NULL DEFAULT 1,
  -- Requested lifetime in seconds, clamped to the instance ceiling.
  requested_ttl_s INTEGER NOT NULL,
  -- RFC3339: hard expiry (open time + requested TTL) and last
  -- exec/port/file activity (drives idle reclamation).
  expires_at TEXT NOT NULL,
  last_activity_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  closed_at TEXT,
  -- Fixed machine word (`idle`, `ttl`, `operator`, …), never a log chain.
  close_reason TEXT
);

CREATE INDEX IF NOT EXISTS idx_sandbox_project ON sandbox(project_id);
CREATE INDEX IF NOT EXISTS idx_sandbox_status ON sandbox(status);

-- Authenticated, revocable, expiring per-port grants. Only the SHA-256
-- digest of a bearer is stored (see `authority::bearer_digest`); the bearer
-- itself is shown once at grant time and never again. A grant resolves only
-- while its sandbox is live (`opening`/`active`), unexpired, and
-- unrevoked — expiry and termination remove the route without the
-- dashboard.
CREATE TABLE IF NOT EXISTS sandbox_port (
  sandbox_id TEXT NOT NULL REFERENCES sandbox(id) ON DELETE CASCADE,
  port INTEGER NOT NULL CHECK (port > 0 AND port < 65536),
  grant_digest TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  revoked_at TEXT,
  created_at TEXT NOT NULL,
  PRIMARY KEY (sandbox_id, port)
);

CREATE INDEX IF NOT EXISTS idx_sandbox_port_expiry ON sandbox_port(expires_at);
