-- Noite runner schema: the complete shape of a fresh database, applied at
-- every boot (`db::connect`) and idempotent: every statement is CREATE ... IF
-- NOT EXISTS.
--
-- Farol 0.3.0's baseline is stamped 300 in schema_version.rs. The runner
-- refuses earlier lineages and populated unstamped files without applying
-- this schema to them. There is no migration from pre-Farol databases.
-- Nothing in this file ALTERs or DROPs (a bare `DROP` would resolve
-- into the ATTACHed metrics.sqlite).

-- Apps: one row per tenant app. Hard DELETE is the only remove path.
CREATE TABLE IF NOT EXISTS app (
  id TEXT PRIMARY KEY NOT NULL,
  slug TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  user_id TEXT NOT NULL DEFAULT 'local',
  status TEXT NOT NULL DEFAULT 'pending',
  subdomain TEXT NOT NULL,
  git_prefix TEXT NOT NULL,
  fleet_bucket TEXT NOT NULL,
  listen_port INTEGER,
  internal_port INTEGER,
  last_deploy_sha TEXT,
  last_error TEXT,
  desired_state TEXT NOT NULL DEFAULT 'running',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  -- Scale to zero (SPEC, Scale to zero): parked since / last woken.
  asleep_since TEXT,
  woke_at TEXT,
  -- The Wrangler config (JSON) the last successful deploy uploaded.
  deployed_config TEXT,
  -- Per-app build/release sandbox uid (host::netisolation, config.rs
  -- BUILD_UID_BASE): NULL until allocated on the app's first build.
  build_uid INTEGER,
  -- The `apps.create` source (JSON) this app was imported from: NULL for a
  -- blank app; lets a failed GitHub/template import be retried (A2).
  import_source TEXT,
  -- The origin sha the app's tree was last synced to: the cloned sha after
  -- an import, the fetched origin tip after a GitHub sync. NULL for a blank
  -- app or an import that predates the sync lane.
  last_sync_sha TEXT

);

-- Commit idempotency receipts (`POST /api/v1/projects/{id}/commits`,
-- `.../promote` with `idempotencyKey`): one row per `(project_id, key)`
-- naming the sha the first request committed, plus a hash of the request
-- body so a reused key with a different body is a 409 instead of a replay.
-- Like every table here: complete shape, idempotent CREATEs only.
CREATE TABLE IF NOT EXISTS commit_idempotency (
  project_id TEXT NOT NULL,
  idem_key TEXT NOT NULL,
  principal_id TEXT NOT NULL,
  sha TEXT NOT NULL,
  body_hash TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, idem_key)
);

-- Build-only receipts (`POST /api/v1/projects/{id}/builds`, stack spec §4.6):
-- one row per accepted non-serving build. `input_key` names the immutable,
-- runner-owned copy of the exact commit the row pinned at admission (a
-- per-build bundle under `build-checks/<slug>/`), so a later ref move or
-- draft delete can never change what a queued build reads. `log` keeps the
-- bounded tail (`log_truncated` records that older bytes were dropped).
-- Terminal rows are receipts: their `build_ms` feed record reads from
-- `created_at` to `updated_at`, and `finished_at` anchors the documented 24 h
-- read horizon. CREATE-only like every table here.
CREATE TABLE IF NOT EXISTS project_build (
  id TEXT PRIMARY KEY NOT NULL,
  project_id TEXT NOT NULL,
  source_ref TEXT NOT NULL,
  sha TEXT NOT NULL,
  input_key TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'success', 'failed', 'stale')),
  error TEXT,
  log TEXT NOT NULL DEFAULT '',
  log_truncated INTEGER NOT NULL DEFAULT 0,
  -- Lines dropped from the head of the bounded tail (schema version 306):
  -- seq numbering over the stored tail offsets by this count so follow
  -- cursors stay stable when older lines fall off.
  log_seq_base INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  started_at TEXT,
  finished_at TEXT,
  -- Measured tenant builder stage only: monotonic milliseconds of the shared
  -- deploy build stage (`deploy::run_build_stage`) from its first tenant step
  -- (CI workflow, install, or a build command) to that stage finishing or
  -- failing in this process. Never queue wait, source fetch, sandbox setup,
  -- deploy-root validation, activation or operator delay. NULL is unknown:
  -- no builder step ran (rejected/pre-build/no-build), the process crashed or
  -- its future was cut mid-stage, or the row was already terminal. A
  -- measured sub-millisecond stage is `0`; an unknown one is never `0`.
  -- Schema version 303 added it (ALTER, preserving existing rows).
  build_stage_ms INTEGER,
  -- Optional post-build check script (`POST .../builds` `script`): the
  -- package.json script name the worker ran after the build stage validated,
  -- and its outcome (`pending`, `passed`, `failed`, `missing`). Both NULL
  -- when no script was requested (and on every pre-313 row): no script ran.
  -- Schema version 313 added them (ALTER, preserving existing rows).
  script_name TEXT,
  script_status TEXT CHECK (script_status IN ('pending', 'passed', 'failed', 'missing'))
);

CREATE INDEX IF NOT EXISTS idx_project_build_queue ON project_build(status, created_at);

CREATE INDEX IF NOT EXISTS idx_project_build_project ON project_build(project_id, created_at);

-- The usage feed's merged `build_ms` scan: terminal rows by close time.
CREATE INDEX IF NOT EXISTS idx_project_build_usage ON project_build(status, updated_at, id);

-- Build idempotency receipts (`POST .../builds` with `idempotencyKey`): one
-- row per `(project_id, key)` naming the build the first request accepted,
-- plus the request body hash so a reused key with a different body is a 409
-- instead of a replay. Project-scoped on purpose (the key names one project
-- operation, whatever principal retries it); `principal_id` rides for audit.
CREATE TABLE IF NOT EXISTS build_idempotency (
  project_id TEXT NOT NULL,
  idem_key TEXT NOT NULL,
  principal_id TEXT NOT NULL,
  build_id TEXT NOT NULL,
  body_hash TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, idem_key)
);

-- Operator transfer exports (stack spec §7 per-app move): one row per
-- `(project_id, operationKey)`. The first request claims the key; a replay
-- with the same body hash serves the stored receipt, a different body is a
-- 409. `receipt` is the exact JSON the export returned — never store keys.
CREATE TABLE IF NOT EXISTS transfer_export (
  project_id TEXT NOT NULL,
  operation_key TEXT NOT NULL,
  principal_id TEXT NOT NULL,
  body_hash TEXT NOT NULL,
  status TEXT NOT NULL,
  receipt TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT,
  PRIMARY KEY (project_id, operation_key)
);

-- Operator transfer imports (stack spec §7 per-app move): one row per
-- (destination project, operationKey), the durable import lock and resume
-- point. The first request claims the key after proving the destination
-- held and empty; a replay with the same body hash serves the stored
-- receipt, a different body is a 409. A stale `running` row is reclaimed
-- and its partial destination state cleared before a fresh install.
CREATE TABLE IF NOT EXISTS transfer_import (
  project_id TEXT NOT NULL,
  operation_key TEXT NOT NULL,
  principal_id TEXT NOT NULL,
  body_hash TEXT NOT NULL,
  status TEXT NOT NULL,
  receipt TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT,
  PRIMARY KEY (project_id, operation_key)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_app_build_uid ON app(build_uid);

CREATE INDEX IF NOT EXISTS idx_app_user ON app(user_id);

-- Preview environments (ROADMAP, Preview environments): one row per branch or
-- workspace preview. An environment is its own cello fleet with its own bucket
-- prefix (`envs/<slug>/<label>`), so it can neither read nor wipe production's
-- bucket, ports or `last_deploy_sha`; `main` is the app itself, never an
-- environment. Hard DELETE is the only remove path, like `app`.
CREATE TABLE IF NOT EXISTS environment (
  id TEXT PRIMARY KEY NOT NULL,
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  -- DNS label: unique per app, the host is `<label>.<slug>.<base>`.
  label TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('branch','workspace')),
  -- `refs/heads/<branch>` for a branch environment,
  -- `refs/previews/<userId>/<branch>` for a workspace preview.
  git_ref TEXT NOT NULL,
  created_by TEXT NOT NULL DEFAULT '',
  fleet_bucket TEXT NOT NULL,
  listen_port INTEGER,
  internal_port INTEGER,
  -- Observed status (AppStatus strings) written by deploy / reconcile.
  status TEXT NOT NULL DEFAULT 'pending',
  desired_state TEXT NOT NULL DEFAULT 'running',
  asleep_since TEXT,
  woke_at TEXT,
  last_deploy_sha TEXT,
  last_deployed_at TEXT,
  -- When the preview auto-seed applied (`noite.seed.sql`, stack spec §6.1):
  -- redeploys skip the seed while this stamp stands, and only a fresh
  -- environment row (new storage) seeds again. Production never seeds.
  seeded_at TEXT,
  -- Members-only by default (ROADMAP): 1 serves the environment publicly.
  public INTEGER NOT NULL DEFAULT 0,
  last_error TEXT,
  -- The Wrangler config (JSON) the last preview deploy uploaded: the data
  -- path resolves a preview's bindings from its own row, never production's
  -- (`app.deployed_config`) and never a tenant-writable bucket object.
  deployed_config TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (app_id, label)
);

CREATE INDEX IF NOT EXISTS idx_environment_app ON environment(app_id);
CREATE INDEX IF NOT EXISTS idx_environment_ref ON environment(app_id, git_ref);
CREATE INDEX IF NOT EXISTS idx_environment_deployed ON environment(last_deployed_at);

-- Deploy attempts: status + capped build/deploy log tail per push.
CREATE TABLE IF NOT EXISTS deploy (
  id TEXT PRIMARY KEY NOT NULL,
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  -- NULL = production. Set for a preview environment's deploy, which never
  -- touches `app.last_deploy_sha` or the app's own status.
  environment_id TEXT REFERENCES environment(id) ON DELETE CASCADE,
  sha TEXT,
  status TEXT NOT NULL DEFAULT 'queued',
  -- Why the run exists (models::DeployIntent): a push/reconcile `deploy`, a
  -- `rollback` to an old sha, an environment `redeploy`, or a `branch` deploy
  -- of one branch's tip to production. Set once, when the
  -- row is created; schema version 101 added it, and older rows read
  -- `'deploy'`.
  intent TEXT NOT NULL DEFAULT 'deploy',
  -- Who asked for this run, when a caller could say: the key's attributable
  -- label ("Ada via key ci") for a key-triggered redeploy, NULL for the
  -- automatic push/tip pipeline. Schema version 103 added it.
  actor TEXT,
  log TEXT NOT NULL DEFAULT '',
  -- The one-line reason a failed/cancelled/stalled run closed with, taken
  -- from the row's own `ERROR:` line. The deploy history shows it in the
  -- row; a successful or in-flight row has none. Schema version 105 added
  -- it. A terminal row is never written again, so `created_at` to
  -- `updated_at` is how long the deploy took (admission to terminal, queue,
  -- staging and activation included) — that span is not builder time.
  error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  -- Measured tenant builder stage only: monotonic milliseconds of
  -- `deploy::run_build_stage` from its first tenant step (CI workflow,
  -- install, or a build command) to that stage finishing or failing in this
  -- process. Never queue/scheduler wait, source fetch, sandbox setup,
  -- deploy-root validation, migrations, release, activation or operator
  -- delay. NULL is unknown: no builder step ran (rejected/pre-build/
  -- no-build), the process crashed or its future was cut mid-stage, or the
  -- row was already terminal. A measured sub-millisecond stage is `0`; an
  -- unknown one is never `0`. Schema version 303 added it (ALTER, preserving
  -- existing rows).
  build_stage_ms INTEGER,
  -- Workload identity the successful deploy serves (see
  -- `deploy::oidc_identity`): the Cello account issuer and federated
  -- issuer the fleet publishes, and the worker subject it mints tokens
  -- for. Stamped on success when the activated config carries OIDC
  -- bindings; NULL otherwise (older rows, non-OIDC deploys). Schema
  -- version 311 added them (ALTER, preserving existing rows).
  workload_issuer TEXT,
  workload_federated_issuer TEXT,
  workload_subject TEXT
);

CREATE INDEX IF NOT EXISTS idx_deploy_app ON deploy(app_id);
CREATE INDEX IF NOT EXISTS idx_deploy_environment ON deploy(environment_id);
-- The automatic-deploy budget reads the newest rows of one target on every
-- annotate and before every automatic deploy: (app, target, newest first).
CREATE INDEX IF NOT EXISTS idx_deploy_target_created
  ON deploy(app_id, environment_id, created_at);

-- Per-app usage metrics, edge analytics, span stats, log ring, errors,
-- watermarks and compaction state live in metrics.sqlite
-- (apps/runner/schema.metrics.sql), ATTACHed as `metrics` — never in this snapshotted
-- file (spec T4.1).

-- Tenant env vars (CF `.dev.vars` model). Names starting with `FLAG_`
-- are feature flags: the settings UI renders them as on/off toggles
-- writing `1`/`0`, and they inject like any other var.
CREATE TABLE IF NOT EXISTS app_env (
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  value TEXT NOT NULL DEFAULT '',
  updated_at TEXT NOT NULL,
  source TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (app_id, name)
);

-- Per-environment variables (stack spec §4.2): a preview never inherits
-- the app's variables, so its rows are the whole environment for the fleet,
-- the build and the release command. Same reserved-name filtering as
-- `app_env` at inject time.
CREATE TABLE IF NOT EXISTS environment_env (
  environment_id TEXT NOT NULL REFERENCES environment(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  value TEXT NOT NULL DEFAULT '',
  updated_at TEXT NOT NULL,
  source TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (environment_id, name)
);

-- Sealed per-project/per-preview env values (stack spec §4.8): `POST …/env`
-- with `secret: true` seals the value under the instance master key
-- instead of storing it in `app_env`/`environment_env`. `owner_kind` is
-- `app` (owner_id = app id) or `environment` (owner_id = environment id).
-- Reads always mask; only the deploy inject path unseals. No FK: the owning
-- row's delete path drops these explicitly (see `service::apps::delete`
-- and `db::delete_environment_row`), so a bygone app can never strand a
-- sealed value no code path reads.
CREATE TABLE IF NOT EXISTS env_secret (
  owner_kind TEXT NOT NULL CHECK (owner_kind IN ('app', 'environment')),
  owner_id TEXT NOT NULL,
  name TEXT NOT NULL,
  nonce BLOB NOT NULL,
  ciphertext BLOB NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (owner_kind, owner_id, name)
);

-- Skip-when-unchanged state for runner-owned cohosted scripts (Void fleets):
-- one content hash per fleet per script (`noite-void-proxy`, later
-- `noite-void-sandbox`). Production keys on `environment_id = ''` (as
-- telemetry does); previews key on the environment id. The app delete
-- cascades; an environment delete drops its rows explicitly
-- (`db::delete_environment_hashes`), so a reused label starts clean.
CREATE TABLE IF NOT EXISTS void_cohost_hash (
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL DEFAULT '',
  script TEXT NOT NULL,
  hash TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (app_id, environment_id, script)
);

-- Tenant app events (LogSnag-style): channel-grouped event log, user
-- property profiles, and latest-value insight widgets. Ingest comes through
-- the control UI (API-key + role gate); the runner only stores and serves.
CREATE TABLE IF NOT EXISTS app_event (
  id TEXT PRIMARY KEY,
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  channel TEXT NOT NULL,
  event TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  icon TEXT NOT NULL DEFAULT '',
  tags TEXT NOT NULL DEFAULT '{}',   -- JSON object, string|number|boolean values
  user_id TEXT NOT NULL DEFAULT '',
  ts TEXT NOT NULL                   -- event time, ISO-8601 UTC, sortable
);

CREATE INDEX IF NOT EXISTS idx_app_event_app_ts ON app_event(app_id, ts DESC);
CREATE INDEX IF NOT EXISTS idx_app_event_app_channel_ts ON app_event(app_id, channel, ts DESC);

-- Per-user property profiles, shallow-merged on identify (last write wins).
CREATE TABLE IF NOT EXISTS app_user_prop (
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  properties TEXT NOT NULL DEFAULT '{}',
  updated_at TEXT NOT NULL,
  PRIMARY KEY (app_id, user_id)
);

-- Latest-value insight widgets (KPIs). num carries $inc arithmetic;
-- value is always the display string.
CREATE TABLE IF NOT EXISTS app_insight (
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  title TEXT NOT NULL,
  value TEXT NOT NULL DEFAULT '',
  num REAL,
  icon TEXT NOT NULL DEFAULT '',
  updated_at TEXT NOT NULL,
  PRIMARY KEY (app_id, title)
);

-- Custom hostnames an app serves on. A claim starts `pending` with a random
-- per-claim token and becomes `verified` once the TXT record at
-- `_noite-challenge.<hostname>` proves ownership (or immediately in `single`
-- tenancy). The edge (Caddyfile), the on-demand TLS gate and the fallback
-- page only honor `verified` rows, and only for apps that are deployed and
-- running. Several apps may hold a `pending` claim for one hostname, but
-- the first to verify wins: at most one row per hostname may be `verified`,
-- enforced by the partial unique index below.
CREATE TABLE IF NOT EXISTS app_domain (
  hostname TEXT NOT NULL,
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'verified')),
  token TEXT NOT NULL DEFAULT '',
  verified_at TEXT,
  created_at TEXT NOT NULL,
  PRIMARY KEY (hostname, app_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_app_domain_verified ON app_domain(hostname) WHERE status = 'verified';

CREATE INDEX IF NOT EXISTS idx_app_domain_app ON app_domain(app_id);

-- Cloudflare-for-SaaS linkage for custom hostnames (stack spec §4.5): one
-- row per claim registered on the instance's zone, holding the CF custom
-- hostname id (needed for delete) and the last CF status seen
-- (`pending`/`active`). The `app_domain` row stays the source of truth for
-- routing; this table only tracks the CF object. No FK: claim removal drops
-- the row explicitly (see `service::domains::remove` and the rival-winner
-- cleanup), so a dropped claim can never strand a CF hostname no path
-- deletes.
CREATE TABLE IF NOT EXISTS domain_cf (
  hostname TEXT NOT NULL,
  app_id TEXT NOT NULL,
  cf_id TEXT NOT NULL,
  cf_status TEXT NOT NULL DEFAULT 'pending',
  updated_at TEXT NOT NULL,
  PRIMARY KEY (hostname, app_id)
);

-- Sentry-compatible error ingest (ROADMAP, Error tracking phase 2): one row
-- per app holding its public ingest key and its stable numeric project id.
-- `project_id` is AUTOINCREMENT, so a deleted app's number is never reused;
-- rotating the key keeps the number. The row cascades with the app, and a
-- fresh database gets it from here while existing installs gain it in
-- migration 9.
CREATE TABLE IF NOT EXISTS app_ingest_key (
  project_id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
  app_id TEXT NOT NULL UNIQUE REFERENCES app(id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- Per-app edge rate limits (SPEC, Edge limits), requests per minute. NULL
-- takes the platform default (NOITE_EDGE_RPM / NOITE_EDGE_APP_RPM), 0 turns
-- the limit off. `memory_mb` overrides the platform fleet memory cap
-- (RUNNER_FLEET_MEMORY_MB) for this app; NULL takes the default.
-- `sleep_after_s` overrides the platform idle-sleep threshold
-- (RUNNER_SLEEP_AFTER_H) for this app in seconds; NULL takes the default,
-- 0 means never. No row means all defaults. A table of its own rather than
-- columns on `app`, so an existing install gains it at boot.
CREATE TABLE IF NOT EXISTS app_limit (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  client_rpm INTEGER,
  app_rpm INTEGER,
  memory_mb INTEGER,
  cpu_max_percent INTEGER,
  pids_max INTEGER,
  sleep_after_s INTEGER,
  updated_at TEXT NOT NULL
);

-- Pending app purges: one row per hard-deleted app whose `git/`, `fleets/`
-- and `envs/` prefixes (and local dirs) still have to be emptied. Written in
-- the same transaction as the app row's DELETE, so a crash, an S3 failure or a
-- wipe stopped by a re-create can never lose the fact that the tenant's data
-- is still in the bucket. The row is removed only when a wipe of the slug's
-- prefixes finished with no app row owning the slug — the delete's background
-- chore, a same-slug create/rename's authoritative wipe, or the resume pass
-- (`host::purge::resume_pending`) at boot and on the reconcile loop.
--
-- `build_uid` is the deleted app's per-app build uid (SPEC, Tenant
-- isolation), reserved here for as long as the wipe is owed: its
-- `builds/<slug>` and `cache/<slug>` trees still exist and are owned by that
-- uid until the wipe removes them, so the allocator must not hand it to a new
-- app before then (`db::alloc::ensure_app_build_uid`).
CREATE TABLE IF NOT EXISTS app_purge (
  app_id TEXT PRIMARY KEY NOT NULL,
  slug TEXT NOT NULL,
  created_at TEXT NOT NULL,
  build_uid INTEGER
);

-- Per-project uid for cloud tenancy (stack spec §4.4): one uid per project
-- covers its fleets AND its builds, and no two projects share one. Rows are
-- never deleted (not even on app delete): a recreated project must never
-- inherit the departed tenant's uid while its trees may still exist, and the
-- app_purge tombstone only reserves the *build* uid. A separate table (not a
-- column on `app`) keeps this allocation independent of the app lifecycle.
-- Exhaustion errors loudly at ensure time; raise RUNNER_APP_UID_RANGE.
CREATE TABLE IF NOT EXISTS app_uid (
  app_id TEXT PRIMARY KEY NOT NULL,
  fleet_uid INTEGER NOT NULL UNIQUE,
  created_at TEXT NOT NULL
);

-- Project labels (stack spec §4.3): the external-owner map Noite never
-- interprets (`outer.owner`, `outer.app`). One row per entry; the app row's
-- DELETE cascades, so a deleted project's labels go with it. Key/value
-- shapes are enforced by the writers, not CHECKs, so a widened vocabulary
-- never needs a table rebuild: key `[a-z0-9.-]{1,64}`, value ≤ 128 bytes,
-- at most 16 entries per project.
CREATE TABLE IF NOT EXISTS project_label (
  project_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  value TEXT NOT NULL,
  PRIMARY KEY (project_id, key)
);

CREATE INDEX IF NOT EXISTS idx_project_label_key ON project_label(key, value);

-- Project-create idempotency receipts: one row per key naming the project
-- the first request created, plus who asked and what they asked for. A
-- retry with the same key, principal, and body returns that project
-- instead of creating a second one; the same key with another principal or
-- body is a 409. Keys are instance-wide because create is an
-- instance-level operation.
CREATE TABLE IF NOT EXISTS project_create_idempotency (
  idem_key TEXT PRIMARY KEY NOT NULL,
  project_id TEXT NOT NULL,
  principal_id TEXT NOT NULL,
  body_hash TEXT NOT NULL,
  created_at TEXT NOT NULL
);

-- In-flight project creates: one row per idempotency key naming the app row
-- the create is still finalizing. Written in the same transaction as that
-- app row, so a crash or a dropped caller between the row and the receipt
-- leaves enough identity for a same-key retry to finish *that* project
-- instead of adopting whatever slug happens to exist. The receipt's
-- existence is the completion marker; this row goes away when it lands (or
-- when the app row is deleted, via the cascade).
CREATE TABLE IF NOT EXISTS project_create_pending (
  idem_key TEXT PRIMARY KEY NOT NULL,
  project_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  principal_id TEXT NOT NULL,
  body_hash TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_project_create_pending_project
  ON project_create_pending(project_id);


-- Scoped bucket keys per tenant scope (SPEC, Scoped credentials): one row per
-- scope (`app:<app_id>`, `env:<env_id>`). Nonce + AES-GCM ciphertext over
-- JSON {access_key, secret_key}; the KEK derives from RUNNER_TOKEN via HKDF,
-- so the bucket snapshot is not a key dump. The plaintext columns are what
-- the runner needs without decrypting: the store handle for revocation, the
-- prefix the key reaches, which store minted it, live vs revoking.
CREATE TABLE IF NOT EXISTS scoped_credential (
  scope TEXT PRIMARY KEY NOT NULL,
  app_id TEXT NOT NULL,
  handle TEXT NOT NULL,
  prefix TEXT NOT NULL,
  store TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'live' CHECK (state IN ('live', 'revoking')),
  nonce BLOB NOT NULL,
  ciphertext BLOB NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_scoped_credential_app ON scoped_credential(app_id);
-- One serialized operator cleanup owner for an abandoned transfer scratch
-- operation. The row is a short-lived lease: a sweep claims it before doing
-- bounded network cleanup, reuse refuses while it exists, and a failed
-- cleanup releases it for a later retry while keeping the credential row.
CREATE TABLE IF NOT EXISTS transfer_scratch_cleanup (
  scope TEXT PRIMARY KEY NOT NULL,
  claimed_at TEXT NOT NULL
);

-- Per-fleet cello operator tokens (SPEC, Tenant isolation): one row per
-- fleet (`app:<app_id>`, `env:<env_id>`, `control` for the reserved control
-- fleet). Nonce + AES-GCM ciphertext over the token; the KEK derives from
-- RUNNER_TOKEN via HKDF with the scope as associated data, exactly like
-- `scoped_credential`, so the bucket snapshot is not a token dump. Minted
-- lazily on first spawn; a fleet respawn reuses the row, so the token is
-- stable across runner restarts.
CREATE TABLE IF NOT EXISTS fleet_operator_token (
  scope TEXT PRIMARY KEY NOT NULL,
  app_id TEXT NOT NULL,
  nonce BLOB NOT NULL,
  ciphertext BLOB NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_fleet_operator_token_app ON fleet_operator_token(app_id);

-- One-time telemetry replay request (SPEC, Observability). Written by
-- `noite-runner telemetry reingest` and by the migration that ships the
-- idempotent ingest; the metrics tick reads it, rewinds the in-memory
-- watermarks to `floor_us` (0 = the retention floor) for `slug` (NULL = every
-- fleet), and deletes the row once it has caught up. A row therefore survives
-- a restart mid-replay. `ingest` replaces a window's aggregates instead of
-- adding to them, so replaying an already-read window is exact.
CREATE TABLE IF NOT EXISTS telemetry_replay (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  floor_us INTEGER NOT NULL,
  slug TEXT,
  requested_at TEXT NOT NULL
);

-- Instance-level settings: key/value rows the runner owns about this install
-- (not about a tenant). `install_id` (random UUIDv4) and `installed_at` are
-- written on first boot and live in this snapshotted database, so the identity
-- survives container recreation; `telemetry_enabled` (absent = on) and
-- `telemetry_last_sent_at` back the opt-out instance heartbeat
-- (host::telemetry_report).
CREATE TABLE IF NOT EXISTS instance_setting (
  key TEXT PRIMARY KEY NOT NULL,
  value TEXT NOT NULL
);

-- Runner-native identity, grants & audit (stack spec §4.1–4.2). Owned by
-- `authority`: opaque bearer grants authenticated synchronously against
-- this database on every request, including offline. Only the SHA-256
-- digest of a bearer is stored — the bearer itself is shown once at mint
-- and never again. All statements are idempotent CREATEs, so existing
-- installs gain the tables at boot with no migration step.

-- Who a grant was issued to: a human operator, a CI key, an agent, or a
-- service product (stack spec §4.3: one per external product, holding a
-- closed instance scope set and minting short-lived project grants for
-- itself). `service` arrives on existing databases via the 300→301
-- migration (`migrate.rs`); fresh databases are created with the full
-- vocabulary.
CREATE TABLE IF NOT EXISTS principal (
  id TEXT PRIMARY KEY NOT NULL,
  kind TEXT NOT NULL DEFAULT 'operator' CHECK (kind IN ('operator', 'ci', 'agent', 'service', 'workload')),
  display TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL,
  disabled_at TEXT
);

-- One row per issued bearer. `token_digest` is the lowercase hex SHA-256 of
-- the bearer; `scopes` is a JSON array of scope names (`project:read`, …,
-- `instance:admin`). `resource_type` is one of `instance`, `project`,
-- `target`: a `project` grant carries `project_id`, a `target` grant carries
-- both ids, and a `target` grant can never widen beyond its target. A grant
-- authenticates only while `revoked_at IS NULL` and unexpired.
CREATE TABLE IF NOT EXISTS grant (
  id TEXT PRIMARY KEY NOT NULL,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  label TEXT NOT NULL DEFAULT '',
  origin TEXT NOT NULL DEFAULT 'manual',
  token_digest TEXT NOT NULL UNIQUE,
  scopes TEXT NOT NULL,
  resource_type TEXT NOT NULL CHECK (resource_type IN ('instance', 'project', 'target')),
  project_id TEXT,
  target_id TEXT,
  expires_at TEXT,
  revoked_at TEXT,
  created_at TEXT NOT NULL
);

-- Project-scoped CI tokens minted by the Void/Cello token routes. The marker
-- distinguishes them from every other bearer a principal holds (OAuth access,
-- session, login, admin grants) so token listings only show minted tokens.
CREATE TABLE IF NOT EXISTS project_token (
  grant_id TEXT PRIMARY KEY NOT NULL REFERENCES grant(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL
);

-- Entitlements (stack spec §4.4 review): what a principal *holds*, with no
-- bearer attached. Bearer rows in `grant` are capabilities (whoever holds
-- the token may call); entitlement rows are the principal's standing
-- (minted at `admin init`, operator invitation acceptance, OAuth consent)
-- and never authenticate on their own. Recovery takeover and principal
-- disable revoke every live *bearer* in the same transaction; entitlements
-- stay, so the recovered human keeps working.
CREATE TABLE IF NOT EXISTS entitlement (
  id TEXT PRIMARY KEY NOT NULL,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  label TEXT NOT NULL DEFAULT '',
  scopes TEXT NOT NULL,
  resource_type TEXT NOT NULL CHECK (resource_type IN ('instance', 'project', 'target')),
  project_id TEXT,
  target_id TEXT,
  created_at TEXT NOT NULL,
  revoked_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_entitlement_principal ON entitlement(principal_id);
-- OAuth 2.1 authorization server (stack spec §4.4): dynamically registered
-- public clients (RFC 7591). Pre-known (app.noite.now) and CIMD clients
-- need no row — the client_id URL itself is the identity. `redirect_uris`
-- is the exact-match set enforced at authorize time; `allow_refresh`
-- gates the offline_access scope (the pre-known first-party console and
-- loopback dev client opt in, as do registered public clients).
CREATE TABLE IF NOT EXISTS oauth_client (
  id TEXT PRIMARY KEY NOT NULL,
  redirect_uris TEXT NOT NULL DEFAULT '[]',
  name TEXT NOT NULL DEFAULT '',
  allow_refresh INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL
);

-- One-time authorization codes: bound to client + redirect_uri + PKCE
-- challenge at mint; claimed atomically at redeem (`consumed_at` set by
-- the single winning UPDATE). 10-minute TTL.
CREATE TABLE IF NOT EXISTS oauth_code (
  id TEXT PRIMARY KEY NOT NULL,
  code_digest TEXT NOT NULL UNIQUE,
  client_id TEXT NOT NULL,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  redirect_uri TEXT NOT NULL,
  challenge TEXT NOT NULL,
  scopes TEXT NOT NULL DEFAULT '[]',
  resource_type TEXT NOT NULL DEFAULT 'instance',
  project_id TEXT,
  target_id TEXT,
  -- Passkey assertion time (Unix seconds) of the operator session that
  -- authorized this code; returned by the token endpoint as `auth_time`.
  auth_time INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_oauth_code_principal ON oauth_code(principal_id);

-- Refresh token families (rotation + reuse-kill): one row per family holds
-- the kill switch (`revoked_at`); each rotation consumes its row and mints
-- the next in the same family. Any use of a consumed (non-latest) row
-- revokes the whole family. Tokens bound to client + principal, 30 d
-- absolute expiry; only digests stored.
CREATE TABLE IF NOT EXISTS oauth_refresh_family (
  family_id TEXT PRIMARY KEY NOT NULL,
  client_id TEXT NOT NULL,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  -- Original passkey assertion time (Unix seconds), preserved across every
  -- refresh rotation so token responses never look freshly authenticated.
  auth_time INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  revoked_at TEXT
);
CREATE TABLE IF NOT EXISTS oauth_refresh (
  id TEXT PRIMARY KEY NOT NULL,
  family_id TEXT NOT NULL REFERENCES oauth_refresh_family(family_id) ON DELETE CASCADE,
  token_digest TEXT NOT NULL UNIQUE,
  scopes TEXT NOT NULL DEFAULT '[]',
  resource_type TEXT NOT NULL DEFAULT 'instance',
  project_id TEXT,
  target_id TEXT,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_oauth_refresh_family ON oauth_refresh(family_id);

-- Consent given per (principal, client): the scope + resource set the
-- human approved. `prompt=none` re-issues only when the request fits
-- inside a stored row (scopes subset, same resource).
CREATE TABLE IF NOT EXISTS oauth_consent (
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  client_id TEXT NOT NULL,
  scopes TEXT NOT NULL DEFAULT '[]',
  resource_type TEXT NOT NULL DEFAULT 'instance',
  project_id TEXT,
  target_id TEXT,
  granted_at TEXT NOT NULL,
  PRIMARY KEY (principal_id, client_id)
);

-- CIMD fetch cache (stack spec §4.4): the fetched document per client_id URL
-- (`document` NULL = negative cache). SSRF-checked before every fetch;
-- entries expire after 1 h (negative: 5 min).
CREATE TABLE IF NOT EXISTS oauth_cimd_cache (
  client_url TEXT PRIMARY KEY NOT NULL,
  document TEXT,
  fetched_at TEXT NOT NULL
);

-- GitHub Actions OIDC trust (stack spec §4.4 Machines): which repositories may
-- exchange a GitHub ID token for a short-lived bearer. `repository` is an
-- exact `owner/repo` match (never a pattern — forks must not match);
-- `repository_id` pins the numeric repo id against renames. `ref_pattern`,
-- `environment_pattern`, and `job_workflow_ref_pattern` are exact strings
-- or simple `*` globs, documented in `authority::oidc`. Each policy owns a
-- `ci` principal (`principal_id`): exchanges mint bearer rows on it.
CREATE TABLE IF NOT EXISTS oidc_trust (
  id TEXT PRIMARY KEY NOT NULL,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  label TEXT NOT NULL DEFAULT '',
  repository TEXT NOT NULL,
  repository_id INTEGER,
  ref_pattern TEXT,
  environment_pattern TEXT,
  job_workflow_ref_pattern TEXT,
  scopes TEXT NOT NULL,
  resource_type TEXT NOT NULL CHECK (resource_type IN ('instance', 'project', 'target')),
  project_id TEXT,
  target_id TEXT,
  created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_oidc_trust_repository ON oidc_trust(repository);

-- JWKS cache for the GitHub OIDC issuer: one row per issuer URL. Served
-- stale when discovery is unreachable; refreshed when the cached keys miss
-- a token's `kid` (rate-limited, see `authority::oidc`). Workload issuers
-- share this table (keyed by their recorded issuer URL).
CREATE TABLE IF NOT EXISTS oidc_jwks_cache (
  issuer TEXT PRIMARY KEY NOT NULL,
  document TEXT NOT NULL,
  fetched_at TEXT NOT NULL
);

-- Cello workload OIDC trust (see `authority::oidc`): one
-- operator-configured policy per project (default: no row, which refuses),
-- and the single-use token ids that keep a minted grant from replaying.
-- The grant itself mints on the policy's `workload` principal with the
-- policy's scopes on the project — never the instance, never a target.
CREATE TABLE IF NOT EXISTS workload_policies (
  id TEXT PRIMARY KEY NOT NULL,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  project_id TEXT NOT NULL UNIQUE,
  scopes TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS workload_jti (
  jti TEXT PRIMARY KEY NOT NULL,
  expires_at INTEGER NOT NULL
);


CREATE INDEX IF NOT EXISTS idx_grant_principal ON grant(principal_id);
CREATE INDEX IF NOT EXISTS idx_grant_digest ON grant(token_digest);

-- Secret-free audit trail: every mutation writes who (`actor_id` /
-- `grant_id`), what (`action`), where (`project_id` / `target_id`), which
-- commit (`sha`, when the mutation pins one), the granted scopes (`scopes`,
-- JSON over the same validated scope vocabulary as `grant.scopes` — never
-- free text) and the `outcome` — never a bearer, key, application datum, or
-- caller-supplied message. `outcome` is a fixed machine word chosen by the
-- writer (`ok`, `refused`, …).
CREATE TABLE IF NOT EXISTS audit_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
  ts TEXT NOT NULL,
  actor_id TEXT NOT NULL DEFAULT '',
  grant_id TEXT NOT NULL DEFAULT '',
  action TEXT NOT NULL,
  project_id TEXT,
  target_id TEXT,
  sha TEXT,
  scopes TEXT NOT NULL DEFAULT '[]',
  outcome TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_audit_log_ts ON audit_log(ts DESC);
CREATE INDEX IF NOT EXISTS idx_audit_log_actor ON audit_log(actor_id, ts DESC);

-- One-use local approval challenges for browser-direct pairing (stack spec
-- §4.3): the operator approves over the mode-0600 Unix admin socket, the
-- browser redeems the code with its PKCE verifier, and redemption mints a
-- user-scoped grant. Only the SHA-256 digest of a code is stored
-- (`code_digest`); redemption always requires the S256 verifier, so a bare
-- code never suffices. `consumed_at` makes the code single-use;
-- `expires_at` bounds its lifetime.
CREATE TABLE IF NOT EXISTS approval (
  code_digest TEXT PRIMARY KEY NOT NULL,
  code_challenge TEXT NOT NULL,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  scopes TEXT NOT NULL,
  resource_type TEXT NOT NULL CHECK (resource_type IN ('instance', 'project', 'target')),
  project_id TEXT,
  target_id TEXT,
  expires_at TEXT NOT NULL,
  consumed_at TEXT,
  created_at TEXT NOT NULL
);
-- The grant lifetime an approval code mints on redemption (stack spec §4.4):
-- a companion row, never an ALTER of `approval`, so installs that predate
-- it keep working (a missing row reads as the 24 h default). Deleted when
-- its code is redeemed; orphan rows from crashed redemptions expire with
-- their code and are never read again.
CREATE TABLE IF NOT EXISTS approval_grant_ttl (
  code_digest TEXT PRIMARY KEY NOT NULL REFERENCES approval(code_digest) ON DELETE CASCADE,
  grant_ttl_secs INTEGER NOT NULL,
  created_at TEXT NOT NULL
);

-- Void platform spike tables (stack spec §13): browser-login requests, upload
-- staging rows, the deploy event stream, Void-created project markers, and
-- uploaded-deployment metadata. Complete shape, like every table here: no
-- ALTERs, no migrations (0.3 is unreleased; fresh installs build this file).
-- One browser-login attempt: the login page shows the request, the operator
-- approves it once, the CLI exchanges it once for a grant.
CREATE TABLE IF NOT EXISTS void_login (
  request_id TEXT PRIMARY KEY NOT NULL,
  code_digest TEXT NOT NULL,
  revealed_code TEXT NOT NULL,
  cli_state TEXT NOT NULL,
  code_challenge TEXT NOT NULL,
  principal_id TEXT,
  scopes_json TEXT,
  resource_type TEXT,
  project_id TEXT,
  target_id TEXT,
  approved INTEGER NOT NULL DEFAULT 0,
  consumed INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL DEFAULT '',
  parent_grant_id TEXT,
  grant_expires_at TEXT
);

-- Single-use upload URL rows: the declared digest/size the PUT must
-- reproduce before the bytes land in the content-addressed store.
CREATE TABLE IF NOT EXISTS void_upload (
  token_digest TEXT PRIMARY KEY NOT NULL,
  project_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  store INTEGER NOT NULL DEFAULT 0,
  staging_id TEXT NOT NULL,
  name TEXT NOT NULL,
  blake3 TEXT,
  md5 TEXT,
  sha256 TEXT,
  size INTEGER NOT NULL,
  received INTEGER NOT NULL DEFAULT 0,
  received_size INTEGER,
  received_md5 TEXT,
  received_sha256 TEXT,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL
);

-- Upload batch ids issued by `store: true` worker-upload-urls requests:
-- finalize must name a live staging row belonging to the same project, so a
-- `workerInput.id` from another project or an arbitrary UUID is refused even
-- when every declared hash is already in the project's module store.
CREATE TABLE IF NOT EXISTS void_worker_store_staging (
  staging_id TEXT PRIMARY KEY NOT NULL,
  project_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL
);

-- The deploy event stream per deployment: the POST handler streams new rows
-- live, the poll endpoint pages them. 1-based `seq` per deployment,
-- matching the CLI's observation contract.
CREATE TABLE IF NOT EXISTS void_deploy_event (
  deployment_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  event_json TEXT NOT NULL,
  PRIMARY KEY (deployment_id, seq)
);

-- Projects created through the Void contract: upload-sourced, no git
-- remote. Only these accept Void uploads; git-sourced projects are refused
-- with a clear message.
CREATE TABLE IF NOT EXISTS void_project (
  app_id TEXT PRIMARY KEY NOT NULL,
  created_at TEXT NOT NULL
);

-- Per-project Void access protection (Noite ID). Absent means public. When
-- protected, project hosts require a Noite ID session and the Worker
-- receives the Void-Access-* identity headers; allowed_groups_json is a
-- JSON array of Noite ID group ids (empty = every active Noite ID user).
CREATE TABLE IF NOT EXISTS project_protection (
  app_id TEXT PRIMARY KEY NOT NULL,
  protected INTEGER NOT NULL DEFAULT 0,
  allowed_groups_json TEXT NOT NULL DEFAULT '[]',
  updated_at TEXT NOT NULL
);

-- Short-lived login state for the Void access edge callback. The state cookie
-- carries the opaque token; only its SHA-256 digest is stored, bound to the
-- project and host, with the same-host return_to target. Single use.
CREATE TABLE IF NOT EXISTS project_access_state (
  state_digest TEXT PRIMARY KEY NOT NULL,
  project_id TEXT NOT NULL,
  host TEXT NOT NULL,
  client_ip TEXT NOT NULL DEFAULT '',
  return_to TEXT NOT NULL,
  expires_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_project_access_state_expires
  ON project_access_state(expires_at);
CREATE INDEX IF NOT EXISTS idx_project_access_state_host
  ON project_access_state(host, expires_at);

-- Uploaded-deployment metadata the target row cannot carry: the
-- client-reported SHA (null when the tree was dirty), the canonical
-- manifest, its digest, and the asset manifest for preflight dedupe.
CREATE TABLE IF NOT EXISTS void_deployment_meta (
  deployment_id TEXT PRIMARY KEY NOT NULL,
  client_sha TEXT,
  synthetic_sha TEXT NOT NULL,
  manifest_json TEXT NOT NULL,
  artifact_digest TEXT NOT NULL,
  asset_manifest_json TEXT NOT NULL,
  created_at TEXT NOT NULL
);

-- The deployment's original sources (Worker source-map source text),
-- retained separately from the Worker bundle in the module CAS so later
-- security scans can read them. `void` 1.15 store deploys record one row per
-- deployment here; the blob itself is in the project's module store at
-- `void-uploads/cas/w/{project_id}/{sha256}`.
CREATE TABLE IF NOT EXISTS void_original_sources (
  deployment_id TEXT PRIMARY KEY NOT NULL,
  sha256 TEXT NOT NULL,
  size INTEGER NOT NULL,
  created_at TEXT NOT NULL
);

-- One CAS blob referenced by one uploaded deployment (`void-uploads/cas/…`).
-- Written when the deploy finalizes (worker modules, original sources and
-- assets); rows for attempts that leave `target_deployment` are pruned, and
-- the CAS GC deletes listed objects with no live row past retention.
CREATE TABLE IF NOT EXISTS void_deployment_blob (
  deployment_id TEXT NOT NULL,
  project_id TEXT NOT NULL,
  object_key TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (deployment_id, object_key)
);
CREATE INDEX IF NOT EXISTS idx_void_deployment_blob_key
  ON void_deployment_blob(object_key);

CREATE INDEX IF NOT EXISTS idx_void_upload_expires ON void_upload(expires_at);
CREATE INDEX IF NOT EXISTS idx_void_worker_store_staging_expires
  ON void_worker_store_staging(expires_at);

-- Short-lived CAS pins: a deploy finalizing staged hashes inserts a pin
-- before reading the blobs and clears it after the deployment's blob rows
-- are recorded, so the CAS GC can never delete a blob between the read and
-- the reference write. `owner` is one per deploy invocation, so clearing a
-- deploy's pins never removes another deploy's pin on the same key. Expired
-- pins (a crashed deploy) are swept.
CREATE TABLE IF NOT EXISTS void_cas_pin (
  object_key TEXT NOT NULL,
  owner TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  PRIMARY KEY (object_key, owner)
);
CREATE INDEX IF NOT EXISTS idx_void_cas_pin_expires ON void_cas_pin(expires_at);

-- Per-project CAS inventory. `staged_blobs`/`staged_bytes` accumulate the
-- listing cycle in progress and are swapped into `blobs`/`bytes` only when
-- a full cycle completes, so gauges keep the last completed cycle meanwhile.
CREATE TABLE IF NOT EXISTS void_cas_usage (
  project_id TEXT PRIMARY KEY NOT NULL,
  blobs INTEGER NOT NULL DEFAULT 0,
  bytes INTEGER NOT NULL DEFAULT 0,
  staged_blobs INTEGER NOT NULL DEFAULT 0,
  staged_bytes INTEGER NOT NULL DEFAULT 0,
  deleted_blobs INTEGER NOT NULL DEFAULT 0,
  deleted_bytes INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL
);

-- CAS GC deletions per project-hour, for the metering feed's GC counters.
CREATE TABLE IF NOT EXISTS void_cas_gc_hour (
  project_id TEXT NOT NULL,
  bucket_hour TEXT NOT NULL,
  blobs INTEGER NOT NULL DEFAULT 0,
  bytes INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (project_id, bucket_hour)
);

-- Persisted pagination cursor for the bounded CAS GC listing pass. One row;
-- a NULL continuation means the next sweep starts a fresh full cycle.
CREATE TABLE IF NOT EXISTS void_cas_gc_state (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  continuation TEXT,
  updated_at TEXT NOT NULL
);

-- Deploy idempotency receipts (`x-void-deploy-idempotency-key`): one row
-- per `(project_id, key)` naming the attempt the first request queued. The
-- farol trigger path owns the same table; `IF NOT EXISTS` keeps both
-- writers independent of boot ordering.
CREATE TABLE IF NOT EXISTS deployment_idempotency (
  project_id TEXT NOT NULL,
  idem_key TEXT NOT NULL,
  deployment_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, idem_key)
);

-- Void operator API core (`/operator/v1`, stack spec §13): elevated operator
-- sessions are short-lived instance-admin grants tracked here so logout and
-- role changes revoke them synchronously; `void_operator_event` keeps the
-- CLI's `/system/events` intent/outcome audit shape; `void_operator_user`
-- holds the operator-only suspension reason (the principal row keeps the
-- disable bit that every authority path already checks).
CREATE TABLE IF NOT EXISTS void_operator_session (
  id TEXT PRIMARY KEY NOT NULL,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  grant_id TEXT NOT NULL REFERENCES grant(id) ON DELETE CASCADE,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_void_operator_session_grant ON void_operator_session(grant_id);
CREATE TABLE IF NOT EXISTS void_operator_event (
  id TEXT PRIMARY KEY NOT NULL,
  actor_id TEXT NOT NULL,
  login TEXT NOT NULL,
  action TEXT NOT NULL,
  target TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending', 'success', 'failed')),
  http_status INTEGER,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_void_operator_event_created
  ON void_operator_event(created_at DESC, id DESC);
CREATE TABLE IF NOT EXISTS void_operator_user (
  principal_id TEXT PRIMARY KEY NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  suspended_reason TEXT,
  updated_at TEXT NOT NULL
);

-- Human operator authentication (stack spec §4.4): humans sign in through
-- Noite ID (`id.<base>`) and receive a runner session here. The signed
-- hand-off state is stateless (HMAC, instance key); the one-time code lives
-- in `identity_operator_code` on the Noite ID side. Passkeys belong only to
-- Noite ID users (`identity_passkey`).
-- One row per live runner session (stack spec §4.4): the cookie
-- `__Host-noite_session` carries the bearer, only its SHA-256 digest is
-- stored. A session authorizes the runner's own `/auth` (and later
-- `/oauth`) endpoints only — never `/api/v1` API calls. `last_seen_at` drives
-- the 12 h idle expiry, `created_at` the 7 d absolute expiry.
-- `revoked_at` is the synchronous kill on logout, principal disable, or
-- admin revocation.
CREATE TABLE IF NOT EXISTS auth_session (
  id TEXT PRIMARY KEY NOT NULL,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  token_digest TEXT NOT NULL UNIQUE,
  created_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  revoked_at TEXT,
  -- Last passkey assertion time (Unix milliseconds) carried from the
  -- Noite ID operator hand-off code; max_age freshness is checked against
  -- this value, never against the session row's creation time.
  auth_time INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_auth_session_principal ON auth_session(principal_id);
CREATE INDEX IF NOT EXISTS idx_auth_session_digest ON auth_session(token_digest);
-- Private preview browser sign-in (stack spec §5.3): one-time codes plus
-- host-bound preview sessions. A code is minted by
-- `GET /api/v1/preview-auth` for one session-authenticated principal and
-- exchanged once on the preview host for a `preview_session` row; the
-- `__noite_preview` cookie carries that row's bearer. Only digests are
-- stored. Codes bind (host, env, target, principal) with a 60 s TTL and
-- die on first exchange (`consumed_at` set by the single winning UPDATE);
-- sessions bind (env, principal) with a 12 h TTL and carry no standing
-- of their own — every admission re-checks the principal (not disabled)
-- and its live `project:preview` entitlement, so revocation lands on the
-- next request. No FK to environments/targets: a deleted preview resolves
-- nowhere and fails closed instead of cascading.
CREATE TABLE IF NOT EXISTS preview_auth_code (
  id TEXT PRIMARY KEY NOT NULL,
  code_digest TEXT NOT NULL UNIQUE,
  host TEXT NOT NULL,
  env_id TEXT NOT NULL,
  target_id TEXT,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  return_path TEXT NOT NULL DEFAULT '/',
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_preview_auth_code_digest ON preview_auth_code(code_digest);
CREATE TABLE IF NOT EXISTS preview_session (
  id TEXT PRIMARY KEY NOT NULL,
  token_digest TEXT NOT NULL UNIQUE,
  env_id TEXT NOT NULL,
  target_id TEXT,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_preview_session_digest ON preview_session(token_digest);
-- Project edge state (stack spec §4.5): one row per project whose edge
-- behavior differs from `active`. No row means `active`. A table of its own
-- rather than a column on `app`, so an existing install gains it at boot.
-- `sleeping` parks through the wake-on-request path; `held`, `suspended`
-- and `expired` answer instance-branded pages from the edge and never
-- reach the fleet.
CREATE TABLE IF NOT EXISTS project_state (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  state TEXT NOT NULL CHECK (state IN ('active','sleeping','held','suspended','expired')),
  updated_at TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT ''
);

-- Migration fence (stack spec §7): one durable row per project that makes its
-- source unavailable for writes while a mover quiesces it. `held` on the edge
-- alone is not a fence — it only changes what visitors see; this row is the
-- gate every writer checks. `prior_state`/`prior_desired` are the snapshot
-- resume restores. A released row stays as `resumed` so a resume replay is
-- still answered; a new quiesce overwrites it with a fresh fence id and key,
-- so an old fence id can never unlock the new hold.
CREATE TABLE IF NOT EXISTS project_fence (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  fence_id TEXT NOT NULL,
  idem_key TEXT NOT NULL,
  principal_id TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('quiescing','quiesced','resuming','resumed')),
  prior_state TEXT NOT NULL DEFAULT 'active',
  prior_desired TEXT NOT NULL DEFAULT 'running',
  hold_state TEXT NOT NULL DEFAULT 'held',
  detail TEXT NOT NULL DEFAULT '',
  started_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  quiesced_at TEXT,
  resumed_at TEXT
);

-- Project write embargo (stack spec §7 move destinations): one row per
-- project created as a transfer destination. The row is the positive,
-- restart-durable gate: every writer refuses while any phase other than
-- `released` is current. `quarantine` is the creation phase; `staging` is an
-- import owner; `staged` has a verified artifact; `preparing` has admitted
-- destination writes (reverse required); `aborting` owns cleanup; `aborted`
-- is terminal. The row is created in the same transaction as the app row.
CREATE TABLE IF NOT EXISTS project_write_embargo (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK (kind IN ('transfer_destination')),
  generation TEXT NOT NULL,
  operation_key TEXT NOT NULL,
  phase TEXT NOT NULL CHECK (phase IN (
    'quarantine','staging','staged','preparing','released','aborting','aborted')),
  owner_principal_id TEXT NOT NULL DEFAULT '',
  claim_token TEXT,
  staged_sha TEXT,
  staged_receipt_sha256 TEXT,
  abort_token TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  staged_at TEXT,
  prepared_at TEXT,
  released_at TEXT,
  aborted_at TEXT
);

-- Durable R2 mutation intents (stack spec §7 phase 4): one create-only row per
-- backend put/delete from just before the child launches until a definitive
-- acknowledgement deletes it. A row stores no key, bucket, body or credential;
-- it only tells quiesce that a remote outcome is still unsettled. An uncertain
-- child leaves its row behind on purpose.
CREATE TABLE IF NOT EXISTS project_data_intent (
  intent_id TEXT PRIMARY KEY NOT NULL,
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  operation TEXT NOT NULL CHECK (operation IN ('put','delete')),
  armed_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_project_data_intent_app ON project_data_intent(app_id);

-- Per-project edge policy (stack spec §4.5): indexing plus the caps the
-- limits API sets. No row means all defaults (`index`, no monthly cap).
-- `month_used` counts this `month_window` (`YYYY-MM`) against
-- `monthly_cap`; the edge reports exact per-minute counts and the runner
-- persists them into `edge_minute` for the usage feed.
CREATE TABLE IF NOT EXISTS project_edge (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  index_policy TEXT NOT NULL DEFAULT 'index' CHECK (index_policy IN ('index','noindex')),
  monthly_cap INTEGER,
  month_used INTEGER NOT NULL DEFAULT 0,
  month_window TEXT NOT NULL DEFAULT '',
  updated_at TEXT NOT NULL
);

-- Exact per-minute request counts per project, written by the runner from
-- the edge's counters for the later usage feed (stack spec §4.5).
-- `minute_ts` is the UTC minute floor (`…T07:42:00Z`).
CREATE TABLE IF NOT EXISTS edge_minute (
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  minute_ts TEXT NOT NULL,
  requests INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (app_id, minute_ts)
);
CREATE INDEX IF NOT EXISTS idx_edge_minute_ts ON edge_minute(minute_ts);

-- One-time look tokens for non-active projects (stack spec §4.5): the
-- SHA-256 hex of the raw token admits a single request past the state
-- page. Raw tokens never touch the database; `used_at` lands when the
-- edge reports the admission and expiry (≤60 s out) bounds the row either
-- way. A table of its own so an existing install gains it at boot.
CREATE TABLE IF NOT EXISTS look_tokens (
  token_hash TEXT PRIMARY KEY NOT NULL,
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  expires_at TEXT NOT NULL,
  used_at TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_look_tokens_app ON look_tokens(app_id);

-- Per-project D1 snapshots (stack spec §4.7): SQL dumps taken through the
-- same mutation lane and slug lock as every other D1 call, stored in the
-- instance bucket under `backups/{slug}/d1/` — outside `fleets/{slug}/`, so
-- tenant-scoped credentials can never reach them. One row per dump of a
-- production database (preview snapshots are out of scope: previews are
-- ephemeral and redeployed, never restored). The app row's DELETE
-- cascades, and the orphaned objects are wiped by the same prefix sweep
-- that owns `backups/{slug}/`.
CREATE TABLE IF NOT EXISTS d1_snapshot (
  id TEXT PRIMARY KEY NOT NULL,
  app_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  database TEXT NOT NULL,
  store_key TEXT NOT NULL,
  note TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL,
  size_bytes INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_d1_snapshot_app_db ON d1_snapshot(app_id, database, created_at DESC);

-- Authoritative D1 byte meter (stack spec §4.4/§4.7), written by the bounded
-- background sampler (`host/d1_usage`) and served as the `d1_bytes` usage
-- gauge. One row per project holds the latest COMPLETE sample: the sum of
-- Cello's measured live bytes for every distinct configured production D1
-- database, the exact `sampledAt`, and the serving-config `revision` the
-- sample belongs to. The feed only serves a row whose revision still matches
-- the app's current deployed config; a partial, failed, overflowed or
-- superseded sample never lands. `bytes` may be 0 only when every configured
-- database is proven never materialized (`samples[*].materialized = false`).
-- `serving_generation` / `serving_deployment_id` name the production
-- activation the sample belongs to; the feed refuses the row once either no
-- longer matches the target, so an identical-config deploy or rollback is
-- unknown until resampled.
-- `samples` is a JSON array of {database, identity, bytes, materialized};
-- no credential, environment or stderr bytes ever enter this row.
CREATE TABLE IF NOT EXISTS d1_usage (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  revision TEXT NOT NULL,
  serving_generation INTEGER NOT NULL DEFAULT 0,
  serving_deployment_id TEXT NOT NULL DEFAULT '',
  bytes INTEGER NOT NULL CHECK (bytes >= 0),
  databases INTEGER NOT NULL,
  samples TEXT NOT NULL DEFAULT '[]',
  window TEXT NOT NULL,
  sampled_at TEXT NOT NULL
);

-- Fair sampler rotation: one row per project, written after every attempt
-- (success, partial or error) so a project that never completes still moves
-- behind the others. `next_attempt_at` is the durable round-robin key; an
-- app row's DELETE cascades this row away.
CREATE TABLE IF NOT EXISTS d1_usage_attempt (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  next_attempt_at TEXT NOT NULL
);

-- Background sampler (`telemetry/storage_usage`) and served as the
-- `durable_bytes` / `r2_bytes` usage gauges. One row per project holds the
-- latest COMPLETE prefix walk: R2 bytes under the fleet prefix's `r2/`
-- segment, every other byte there (D1 SQLite files, journals and the
-- co-located engine state) as durable bytes, the walk's UTC hour as
-- `window` and its exact `sampled_at`. The feed serves a row only while its
-- hour is still current; a failed, timed-out or truncated walk stores
-- nothing, so the project is absent (unknown, never zero) until a complete
-- walk lands. Zero is explicit only for a complete walk over an empty
-- prefix. No key names or credentials ever enter this row.
CREATE TABLE IF NOT EXISTS storage_usage (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  r2_bytes INTEGER NOT NULL CHECK (r2_bytes >= 0),
  durable_bytes INTEGER NOT NULL CHECK (durable_bytes >= 0),
  window TEXT NOT NULL,
  sampled_at TEXT NOT NULL
);

-- Fair sampler rotation: one row per project, written after every attempt
-- (success or failure) so a project that never completes still moves behind
-- the others. `next_attempt_at` is the durable round-robin key; an app
-- row's DELETE cascades this row away.
CREATE TABLE IF NOT EXISTS storage_usage_attempt (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  next_attempt_at TEXT NOT NULL
);

-- Per-project data policies set through PUT …/limits (stack spec §4.7):
-- log retention in days and D1 snapshots kept per database. Absent means
-- the platform defaults (24 h of logs, 7 snapshots per database). A table
-- of its own (not columns on `app_limit`) so an existing install gains it
-- at boot with no forward migration step.
CREATE TABLE IF NOT EXISTS project_retention (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  log_retention_days INTEGER,
  backups_keep INTEGER,
  updated_at TEXT NOT NULL
);

-- Browser telemetry switch (direct-ingress beacons): one row per project
-- that turned beacon intake off. No row means ON, so every existing and
-- newly created project reports until explicitly opted out. A table of its
-- own (not a `project_edge` column, whose delete-on-default writer would
-- silently reset it) so an existing install gains it at boot with no
-- forward migration step.
CREATE TABLE IF NOT EXISTS project_browser_telemetry (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  updated_at TEXT NOT NULL,
  updated_by TEXT NOT NULL DEFAULT ''
);

-- Noite ID (beta.9): the per-instance end-user identity provider served on
-- `id.<base>` (Pocket ID model). End users, their passkeys, groups and
-- memberships are a directory entirely separate from operator `principal`
-- rows; only the credentials are host-bound to `id.<base>`. Every table is
-- CREATE-only and idempotent so an existing install gains the directory at
-- boot. Secrets (session/access/refresh/code/invite values) are stored only
-- as SHA-256 digests; OIDC signing keys are sealed with the instance master
-- key.
CREATE TABLE IF NOT EXISTS identity_user (
  id TEXT PRIMARY KEY NOT NULL,
  email TEXT NOT NULL DEFAULT '',
  email_verified INTEGER NOT NULL DEFAULT 0,
  username TEXT NOT NULL DEFAULT '',
  name TEXT NOT NULL DEFAULT '',
  disabled_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_identity_user_email
  ON identity_user(lower(email)) WHERE email <> '';
CREATE UNIQUE INDEX IF NOT EXISTS idx_identity_user_username
  ON identity_user(lower(username)) WHERE username <> '';

-- One row per end-user passkey: same COSE shape the operator passkeys store
-- (`webauthn::{verify_registration, verify_assertion}` verifies both).
CREATE TABLE IF NOT EXISTS identity_passkey (
  cred_id TEXT PRIMARY KEY NOT NULL,
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  alg INTEGER NOT NULL,
  cose_key BLOB NOT NULL,
  sign_count INTEGER NOT NULL DEFAULT 0,
  transports TEXT NOT NULL DEFAULT '[]',
  aaguid TEXT NOT NULL DEFAULT '',
  label TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL,
  last_used_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_passkey_user ON identity_passkey(user_id);

CREATE TABLE IF NOT EXISTS identity_group (
  id TEXT PRIMARY KEY NOT NULL,
  name TEXT NOT NULL UNIQUE,
  created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS identity_group_member (
  group_id TEXT NOT NULL REFERENCES identity_group(id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  PRIMARY KEY (group_id, user_id)
);
CREATE INDEX IF NOT EXISTS idx_identity_group_member_user ON identity_group_member(user_id);

-- End-user sessions on `id.<base>`: the `__Host-noite_id_session` cookie
-- carries the bearer; only its digest is stored. Sliding idle + absolute
-- expiry (checked against `last_seen_at` / `created_at`).
CREATE TABLE IF NOT EXISTS identity_session (
  id TEXT PRIMARY KEY NOT NULL,
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  token_digest TEXT NOT NULL UNIQUE,
  auth_method TEXT NOT NULL DEFAULT 'email_code'
    CHECK (auth_method IN ('passkey', 'email_code')),
  created_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_session_user ON identity_session(user_id);
CREATE INDEX IF NOT EXISTS idx_identity_session_digest ON identity_session(token_digest);

-- WebAuthn ceremonies on id.<base>: single use, 5-minute TTL, bound to the
-- exact RP ID + origin. `user_id` may name a not-yet-created user for open
-- sign-up (the id the browser sees as user.id); `token_digest` binds an
-- invitation or an open-registration ceremony.
CREATE TABLE IF NOT EXISTS identity_challenge (
  id TEXT PRIMARY KEY NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('register', 'login', 'add_passkey')),
  user_id TEXT,
  token_digest TEXT,
  challenge TEXT NOT NULL,
  rp_id TEXT NOT NULL,
  origin TEXT NOT NULL,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_challenge_user ON identity_challenge(user_id);

-- Admin invitation links: one-time bearer in the URL fragment, digest only.
-- Optional email pre-fills the account; `groups` is a JSON array of group
-- ids granted on acceptance. 7-day TTL.
CREATE TABLE IF NOT EXISTS identity_invitation (
  id TEXT PRIMARY KEY NOT NULL,
  token_digest TEXT NOT NULL UNIQUE,
  email TEXT NOT NULL DEFAULT '',
  name TEXT NOT NULL DEFAULT '',
  groups TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_invitation_digest ON identity_invitation(token_digest);

-- One human operator principal links to exactly one Noite ID user, and one
-- Noite ID user links to at most one operator principal (both directions
-- unique). Service, CI and agent principals never have a row. Deleting
-- either side clears the link.
CREATE TABLE IF NOT EXISTS principal_identity (
  principal_id TEXT PRIMARY KEY NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  identity_user_id TEXT NOT NULL UNIQUE REFERENCES identity_user(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL
);

-- One-time Noite ID sign-in handoff codes minted on id.<base> after the
-- linked user authenticates: single use, 60 s TTL, bound to the exact API
-- origin. The raw value travels only in the callback query; only its digest
-- is stored here.
CREATE TABLE IF NOT EXISTS identity_operator_code (
  id TEXT PRIMARY KEY NOT NULL,
  code_digest TEXT NOT NULL UNIQUE,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  identity_user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  origin TEXT NOT NULL,
  -- Digest of the signed hand-off state's per-flow sid; redemption must
  -- present the same state.
  state_digest TEXT NOT NULL DEFAULT '',
  -- Last passkey assertion time (Unix milliseconds) of the Noite ID
  -- session that minted this code; copied into the runner session.
  auth_time INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_operator_code_digest
  ON identity_operator_code(code_digest);

-- Operator invitations (bootstrap, admin invite and `/api/v1/invites`): a
-- Noite ID invitation link in the URL fragment, bound to the operator
-- principal and its entitlement grants. Accepting creates or claims a
-- Noite ID user and links it to that principal. Digest only; single use.
CREATE TABLE IF NOT EXISTS operator_invitation (
  id TEXT PRIMARY KEY NOT NULL,
  token_digest TEXT NOT NULL UNIQUE,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  label TEXT NOT NULL DEFAULT '',
  email TEXT NOT NULL DEFAULT '',
  name TEXT NOT NULL DEFAULT '',
  groups TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_operator_invitation_principal
  ON operator_invitation(principal_id);

-- Noite ID account recovery for a linked operator: one-time fragment token
-- that adds a passkey to the linked identity user and applies Noite ID's
-- takeover rules (old passkeys, identity sessions and operator sessions are
-- revoked). Digest only; single use.
CREATE TABLE IF NOT EXISTS identity_recovery (
  id TEXT PRIMARY KEY NOT NULL,
  token_digest TEXT NOT NULL UNIQUE,
  principal_id TEXT NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
  identity_user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_recovery_principal
  ON identity_recovery(principal_id);

-- Instance settings owned by Noite ID (`signup_open`).
CREATE TABLE IF NOT EXISTS identity_setting (
  key TEXT PRIMARY KEY NOT NULL,
  value TEXT NOT NULL
);

-- Registered OIDC clients. A confidential client carries only the SHA-256
-- digest of its high-entropy secret (shown once at creation/rotation);
-- public clients authenticate with PKCE alone. `redirect_uris` carries the
-- Pocket ID patterns (`*` / `**`); `allowed_groups` names group ids and an
-- empty list is deny-all unless `open_to_all` is set.
CREATE TABLE IF NOT EXISTS identity_client (
  id TEXT PRIMARY KEY NOT NULL,
  name TEXT NOT NULL,
  secret_hash TEXT,
  public INTEGER NOT NULL DEFAULT 0 CHECK (public IN (0, 1)),
  redirect_uris TEXT NOT NULL DEFAULT '[]',
  post_logout_redirect_uris TEXT NOT NULL DEFAULT '[]',
  allowed_groups TEXT NOT NULL DEFAULT '[]',
  open_to_all INTEGER NOT NULL DEFAULT 0 CHECK (open_to_all IN (0, 1)),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS identity_consent (
  client_id TEXT NOT NULL REFERENCES identity_client(id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  scopes TEXT NOT NULL DEFAULT '[]',
  granted_at TEXT NOT NULL,
  PRIMARY KEY (client_id, user_id)
);
CREATE INDEX IF NOT EXISTS idx_identity_consent_user ON identity_consent(user_id);

-- One-time OIDC authorization codes: bound to client + exact redirect_uri +
-- PKCE challenge + nonce; 10-minute TTL; consumed atomically.
CREATE TABLE IF NOT EXISTS identity_auth_code (
  id TEXT PRIMARY KEY NOT NULL,
  code_digest TEXT NOT NULL UNIQUE,
  client_id TEXT NOT NULL REFERENCES identity_client(id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  redirect_uri TEXT NOT NULL,
  scopes TEXT NOT NULL DEFAULT '[]',
  nonce TEXT,
  code_challenge TEXT,
  code_challenge_method TEXT,
  auth_time INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_auth_code_client ON identity_auth_code(client_id);

-- Refresh tokens rotate per family; reuse of a consumed token revokes the
-- whole family. Digests only, 30-day absolute expiry.
CREATE TABLE IF NOT EXISTS identity_refresh_token (
  id TEXT PRIMARY KEY NOT NULL,
  family_id TEXT NOT NULL,
  token_digest TEXT NOT NULL UNIQUE,
  client_id TEXT NOT NULL REFERENCES identity_client(id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  scopes TEXT NOT NULL DEFAULT '[]',
  -- Original login / passkey assertion time (Unix seconds); reused for
  -- refreshed ID tokens instead of claiming the refresh time.
  auth_time INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT,
  revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_refresh_family ON identity_refresh_token(family_id);
CREATE INDEX IF NOT EXISTS idx_identity_refresh_digest ON identity_refresh_token(token_digest);

CREATE TABLE IF NOT EXISTS identity_access_token (
  id TEXT PRIMARY KEY NOT NULL,
  token_digest TEXT NOT NULL UNIQUE,
  client_id TEXT NOT NULL REFERENCES identity_client(id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  scopes TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_access_digest ON identity_access_token(token_digest);
CREATE INDEX IF NOT EXISTS idx_identity_access_user ON identity_access_token(user_id);

-- OIDC signing keys: active key signs, rotated keys stay published in the
-- JWKS until deleted. Private material is AES-GCM sealed with the instance
-- master key (`identity-oidc-signing` context, AAD = kid).
CREATE TABLE IF NOT EXISTS identity_signing_key (
  kid TEXT PRIMARY KEY NOT NULL,
  alg TEXT NOT NULL DEFAULT 'ES256',
  nonce BLOB NOT NULL,
  sealed_private BLOB NOT NULL,
  public_jwk TEXT NOT NULL,
  created_at TEXT NOT NULL,
  retired_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_signing_created ON identity_signing_key(created_at DESC);

-- Email sign-in/recovery codes: short-lived, single use, digest only.
CREATE TABLE IF NOT EXISTS identity_email_code (
  id TEXT PRIMARY KEY NOT NULL,
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  code_digest TEXT NOT NULL,
  failed_attempts INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_email_code_user ON identity_email_code(user_id);

-- Per-user email-code failure window: five misses in 15 minutes locks email
-- sign-in/verification and burns every live code; a correct code resets it.
CREATE TABLE IF NOT EXISTS identity_email_attempt (
  user_id TEXT PRIMARY KEY NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  failed_attempts INTEGER NOT NULL DEFAULT 0,
  window_started_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- Edge authorization hand-off (IdentityEdge contract): one-time code bound
-- to (project_id, host), 60 s TTL, single use.
CREATE TABLE IF NOT EXISTS identity_edge_code (
  id TEXT PRIMARY KEY NOT NULL,
  code_digest TEXT NOT NULL UNIQUE,
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  project_id TEXT NOT NULL,
  host TEXT NOT NULL,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_edge_code_digest ON identity_edge_code(code_digest);

-- Edge visitor sessions on protected project hosts: `__Host-noite_access`
-- carries the bearer, only its digest is stored. Bound to (project, host),
-- sliding 24 h idle and 30 d absolute, re-checks the user on every resolve.
CREATE TABLE IF NOT EXISTS identity_edge_session (
  id TEXT PRIMARY KEY NOT NULL,
  token_digest TEXT NOT NULL UNIQUE,
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  project_id TEXT NOT NULL,
  host TEXT NOT NULL,
  created_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  idle_expires_at TEXT NOT NULL,
  absolute_expires_at TEXT NOT NULL,
  revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_identity_edge_session_digest ON identity_edge_session(token_digest);
CREATE INDEX IF NOT EXISTS idx_identity_edge_session_user ON identity_edge_session(user_id);

-- First-use consent for `/edge/authorize` per (user, project): the visitor
-- approves handing their identity (email only when verified, name, groups)
-- to the project's host. Revocable from the account page.
CREATE TABLE IF NOT EXISTS identity_edge_consent (
  user_id TEXT NOT NULL REFERENCES identity_user(id) ON DELETE CASCADE,
  project_id TEXT NOT NULL,
  host TEXT NOT NULL,
  granted_at TEXT NOT NULL,
  PRIMARY KEY (user_id, project_id)
);

-- Void platform email (`/projects/{id}/email/*` and the platform proxy email
-- send path). Noite configures one operator SMTP relay; per-project state
-- (verified destinations, alias, custom domains, quotas, 30-day metadata
-- logs and idempotency records) lives here. All rows are runner-owned and
-- only the platform API or the token-authenticated proxy send route write
-- them.

-- Recipient addresses allowed to receive project mail when the operator
-- policy is `verified`. A destination starts pending; clicking the emailed
-- verification link flips it to verified. `verify_token_digest` is the
-- SHA-256 hex of the link token, never the token itself. `source` marks the
-- creator's auto-registered account address.
CREATE TABLE IF NOT EXISTS email_destination (
  id TEXT PRIMARY KEY NOT NULL,
  project_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  address TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending', 'verified', 'failed')),
  verify_token_digest TEXT,
  verify_expires_at TEXT,
  created_at TEXT NOT NULL,
  verified_at TEXT,
  source TEXT NOT NULL DEFAULT 'user',
  UNIQUE (project_id, address)
);
CREATE INDEX IF NOT EXISTS idx_email_destination_project ON email_destination(project_id, created_at);

-- Per-project shared-mail alias (`void email alias <name>`): permanent and
-- globally unique on the shared mail domain. The project slug address keeps
-- working beside it.
CREATE TABLE IF NOT EXISTS email_project_settings (
  project_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  alias TEXT NOT NULL UNIQUE,
  created_at TEXT NOT NULL
);

-- Custom sender domains registered per project. Ownership is proven by a
-- DNS TXT record at `_noite-email.<domain>` carrying
-- `noite-email-verify=<verify_token>`; `status` is `pending` until sync
-- observes it, then `ready` (Void's row status). One domain belongs to one
-- project. `ingress_secret` rotates through the rotate-secret route.
CREATE TABLE IF NOT EXISTS email_domain (
  domain TEXT PRIMARY KEY NOT NULL,
  project_id TEXT NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  status TEXT NOT NULL CHECK (status IN ('pending', 'ready', 'disabled')),
  verify_token TEXT NOT NULL,
  ingress_secret TEXT NOT NULL,
  created_at TEXT NOT NULL,
  verified_at TEXT,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_email_domain_project ON email_domain(project_id, domain);

-- Retained email setup/domain operations (`GET .../email/operations/{id}`)
-- so an interrupted client can reconcile. `readiness_json` is the same
-- inbound/outbound/management object row responses carry.
CREATE TABLE IF NOT EXISTS email_operation (
  project_id TEXT NOT NULL,
  operation_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending', 'completed', 'failed', 'unknown')),
  readiness_json TEXT NOT NULL,
  error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (project_id, operation_id)
);

-- Send idempotency records kept 30 days. Repeating a key with the same
-- digest replays `body_json` at `status`; a different digest refuses with
-- IDEMPOTENCY_CONFLICT.
CREATE TABLE IF NOT EXISTS email_idempotency (
  project_id TEXT NOT NULL,
  idem_key TEXT NOT NULL,
  digest TEXT NOT NULL,
  status INTEGER NOT NULL,
  body_json TEXT NOT NULL,
  operation_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  PRIMARY KEY (project_id, idem_key)
);
CREATE INDEX IF NOT EXISTS idx_email_idempotency_expires ON email_idempotency(expires_at);

-- Email attempt/log metadata retained 30 days. One row per recipient
-- attempt, inserted as `attempt_started` before provider submission and
-- updated with its final state, provider reference and error code. Never
-- stores subjects, bodies, attachments or credentials. No FK to app: after
-- project deletion its id still reads until the 30-day retention lapses.
CREATE TABLE IF NOT EXISTS email_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id TEXT NOT NULL,
  operation_id TEXT NOT NULL,
  timestamp TEXT NOT NULL,
  direction TEXT NOT NULL CHECK (direction IN ('sent', 'received')),
  recipient TEXT,
  status TEXT NOT NULL,
  error_code TEXT,
  provider_reference TEXT
);
CREATE INDEX IF NOT EXISTS idx_email_log_project_time ON email_log(project_id, timestamp DESC, id DESC);

-- Per-project quota overrides set through the operator email limit route;
-- absent columns fall back to NOITE_EMAIL_MONTHLY_LIMIT /
-- NOITE_EMAIL_MINUTE_LIMIT.
CREATE TABLE IF NOT EXISTS email_limit (
  project_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  monthly INTEGER,
  burst INTEGER,
  updated_at TEXT NOT NULL
);

-- Per-project error alert settings (Void error-alert-monitor port). Absent row
-- means enabled with the default recipients: the linked Noite ID emails of
-- principals holding `instance:admin`. `recipients_json` is the explicit list
-- ([] = use defaults). New CREATE-only tables apply at boot on existing
-- installs with no forward step.
CREATE TABLE IF NOT EXISTS error_alert_setting (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  recipients_json TEXT NOT NULL DEFAULT '[]',
  updated_at TEXT NOT NULL
);

-- Monitor window state per project (the Durable Object storage of Void's
-- ErrorAlertMonitor): accumulated occurrence count, the first/last error
-- bounds in Unix milliseconds, the last alert time and the scheduled alarm
-- (`due_at_ms`). The runner job claims a due alert (`claim_token`, lease
-- `claimed_until_ms`), tracks per-recipient deliveries in `delivered_json`
-- so a retry only sends to the rest, and keeps the count on a failed send.
CREATE TABLE IF NOT EXISTS error_alert_state (
  app_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
  count INTEGER NOT NULL DEFAULT 0,
  first_error_ms INTEGER,
  last_error_ms INTEGER,
  last_alert_ms INTEGER,
  due_at_ms INTEGER,
  delivered_json TEXT NOT NULL DEFAULT '[]',
  claim_token TEXT,
  claimed_until_ms INTEGER,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_error_alert_state_due
  ON error_alert_state(due_at_ms) WHERE due_at_ms IS NOT NULL;
