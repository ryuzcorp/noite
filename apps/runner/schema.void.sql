-- Void platform tables (stack spec §13 and the Void contract): logins,
-- uploads, deploy events and metadata, CAS pin/usage/gc, deploy idempotency
-- receipts, operator sessions/events/users, and project/instance email
-- state. The complete shape also lives in `schema.sql`; this file is the
-- boot's own application of that shape, executed once at boot via
-- `db::ensure_boot_schema` (plus the 308-shape heal in code). Nothing here
-- ALTERs: 0.3 is unreleased, so tables take their final shape on a fresh
-- install.
CREATE TABLE IF NOT EXISTS void_login (
    request_id TEXT PRIMARY KEY,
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
CREATE TABLE IF NOT EXISTS void_upload (
    token_digest TEXT PRIMARY KEY,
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
CREATE TABLE IF NOT EXISTS void_worker_store_staging (
    staging_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS void_deploy_event (
    deployment_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    event_json TEXT NOT NULL,
    PRIMARY KEY (deployment_id, seq)
);
CREATE TABLE IF NOT EXISTS void_project (app_id TEXT PRIMARY KEY, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS project_protection (
    app_id TEXT PRIMARY KEY NOT NULL,
    protected INTEGER NOT NULL DEFAULT 0,
    allowed_groups_json TEXT NOT NULL DEFAULT '[]',
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS project_access_state (
    state_digest TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL,
    host TEXT NOT NULL,
    client_ip TEXT NOT NULL DEFAULT '',
    return_to TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS void_deployment_meta (
    deployment_id TEXT PRIMARY KEY,
    client_sha TEXT,
    synthetic_sha TEXT NOT NULL,
    manifest_json TEXT NOT NULL,
    artifact_digest TEXT NOT NULL,
    asset_manifest_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS void_original_sources (
    deployment_id TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL,
    size INTEGER NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS void_deployment_blob (
    deployment_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    object_key TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (deployment_id, object_key)
);
CREATE INDEX IF NOT EXISTS idx_void_deployment_blob_key ON void_deployment_blob(object_key);
CREATE INDEX IF NOT EXISTS idx_void_upload_expires ON void_upload(expires_at);
CREATE INDEX IF NOT EXISTS idx_void_worker_store_staging_expires ON void_worker_store_staging(expires_at);
CREATE TABLE IF NOT EXISTS void_cas_pin (
    object_key TEXT NOT NULL,
    owner TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    PRIMARY KEY (object_key, owner)
);
CREATE INDEX IF NOT EXISTS idx_void_cas_pin_expires ON void_cas_pin(expires_at);
CREATE TABLE IF NOT EXISTS void_cas_usage (
    project_id TEXT PRIMARY KEY,
    blobs INTEGER NOT NULL DEFAULT 0,
    bytes INTEGER NOT NULL DEFAULT 0,
    staged_blobs INTEGER NOT NULL DEFAULT 0,
    staged_bytes INTEGER NOT NULL DEFAULT 0,
    deleted_blobs INTEGER NOT NULL DEFAULT 0,
    deleted_bytes INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS void_cas_gc_hour (
    project_id TEXT NOT NULL,
    bucket_hour TEXT NOT NULL,
    blobs INTEGER NOT NULL DEFAULT 0,
    bytes INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (project_id, bucket_hour)
);
CREATE TABLE IF NOT EXISTS void_cas_gc_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    continuation TEXT,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS deployment_idempotency ( project_id TEXT NOT NULL, idem_key TEXT NOT NULL, deployment_id TEXT NOT NULL, created_at TEXT NOT NULL, PRIMARY KEY (project_id, idem_key) );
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
CREATE INDEX IF NOT EXISTS idx_void_operator_event_created ON void_operator_event(created_at DESC, id DESC);
CREATE TABLE IF NOT EXISTS void_operator_user (
    principal_id TEXT PRIMARY KEY NOT NULL REFERENCES principal(id) ON DELETE CASCADE,
    suspended_reason TEXT,
    updated_at TEXT NOT NULL
);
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
CREATE TABLE IF NOT EXISTS email_project_settings (
    project_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
    alias TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL
);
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
CREATE TABLE IF NOT EXISTS instance_email_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    operation_id TEXT NOT NULL,
    timestamp TEXT NOT NULL,
    recipient TEXT NOT NULL,
    status TEXT NOT NULL,
    error_code TEXT
);
CREATE INDEX IF NOT EXISTS idx_instance_email_log_time ON instance_email_log(timestamp DESC, id DESC);
CREATE TABLE IF NOT EXISTS email_limit (
    project_id TEXT PRIMARY KEY NOT NULL REFERENCES app(id) ON DELETE CASCADE,
    monthly INTEGER,
    burst INTEGER,
    updated_at TEXT NOT NULL
);
