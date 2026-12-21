-- Noite Replay runs and reports (stack spec §3.3, §7.2): the queued run
-- with its pinned inputs, the immutable verdict report, and revokable
-- report links. Executed once at boot via `db::ensure_boot_schema`; no
-- migration version, no backfill.
CREATE TABLE IF NOT EXISTS replay_run ( id TEXT PRIMARY KEY NOT NULL, project_id TEXT NOT NULL, base_sha TEXT NOT NULL, head_sha TEXT NOT NULL, scenario_digest TEXT NOT NULL, fixture_digests TEXT NOT NULL, input_fingerprint TEXT NOT NULL, status TEXT NOT NULL, side_error TEXT, base_artifact TEXT, head_artifact TEXT, cello_version TEXT NOT NULL DEFAULT '', runner_version TEXT NOT NULL DEFAULT '', fence TEXT NOT NULL DEFAULT '', report_id TEXT, scenario_text TEXT NOT NULL DEFAULT '', fixtures_text TEXT NOT NULL DEFAULT '{}', env_text TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL, updated_at TEXT NOT NULL );
CREATE INDEX IF NOT EXISTS idx_replay_run_project ON replay_run(project_id, created_at DESC);
CREATE TABLE IF NOT EXISTS replay_report ( id TEXT PRIMARY KEY NOT NULL, replay_id TEXT NOT NULL UNIQUE, verdict TEXT NOT NULL, step_diffs TEXT NOT NULL, table_diffs TEXT NOT NULL, truncated INTEGER NOT NULL DEFAULT 0, base_schema TEXT NOT NULL DEFAULT '', head_schema TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL );
CREATE TABLE IF NOT EXISTS replay_report_link ( id TEXT PRIMARY KEY NOT NULL, replay_id TEXT NOT NULL, token_digest TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL, expires_at TEXT, revoked_at TEXT );
