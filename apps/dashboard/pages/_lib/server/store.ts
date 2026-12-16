// D1 access for the instance registry and pending OAuth rows. Every query is
// parameterized; token columns never leave the server except through the
// refresh path.

export type InstanceKind = "connected" | "managed";
export type InstanceStatus = "ok" | "needs_reconnect" | "unreachable";

export interface InstanceRow {
  id: string;
  owner_user_id: string;
  kind: InstanceKind;
  display_name: string;
  api_origin: string;
  issuer: string;
  authorization_endpoint: string;
  token_endpoint: string;
  revocation_endpoint: string;
  client_id: string;
  scope: string;
  status: InstanceStatus;
  status_message: string | null;
  access_token_enc: string | null;
  access_expires_at: number | null;
  refresh_token_enc: string | null;
  refresh_lease_until: number | null;
  refresh_lease_owner: string | null;
  created_at: number;
  updated_at: number;
  last_used_at: number | null;
}

export interface PendingRow {
  state: string;
  owner_user_id: string;
  instance_id: string | null;
  api_origin: string;
  issuer: string;
  authorization_endpoint: string;
  token_endpoint: string;
  revocation_endpoint: string;
  display_name: string;
  kind: InstanceKind;
  nonce: string;
  code_verifier: string;
  redirect_uri: string;
  client_id: string;
  scope: string;
  created_at: number;
  expires_at: number;
}

export interface PublicInstance {
  id: string;
  kind: InstanceKind;
  displayName: string;
  apiOrigin: string;
  issuer: string;
  scope: string;
  scopes: string[];
  status: InstanceStatus;
  statusMessage: string | null;
  createdAt: number;
  updatedAt: number;
  lastUsedAt: number | null;
}

export function scopesOf(scope: string): string[] {
  return scope
    .split(/\s+/u)
    .map((item) => item.trim())
    .filter((item) => item !== "");
}

export function toPublicInstance(row: InstanceRow): PublicInstance {
  return {
    id: row.id,
    kind: row.kind,
    displayName: row.display_name,
    apiOrigin: row.api_origin,
    issuer: row.issuer,
    scope: row.scope,
    scopes: scopesOf(row.scope),
    status: row.status,
    statusMessage: row.status_message,
    createdAt: row.created_at,
    updatedAt: row.updated_at,
    lastUsedAt: row.last_used_at,
  };
}

export function getInstance(db: D1Database, id: string): Promise<InstanceRow | null> {
  return db.prepare("SELECT * FROM instance WHERE id = ? LIMIT 1").bind(id).first<InstanceRow>();
}

export function getOwnedInstance(
  db: D1Database,
  id: string,
  ownerUserId: string,
): Promise<InstanceRow | null> {
  return db
    .prepare("SELECT * FROM instance WHERE id = ? AND owner_user_id = ? LIMIT 1")
    .bind(id, ownerUserId)
    .first<InstanceRow>();
}

export async function listInstances(db: D1Database, ownerUserId: string): Promise<InstanceRow[]> {
  const result = await db
    .prepare(
      `SELECT * FROM instance WHERE owner_user_id = ?
       ORDER BY last_used_at IS NULL, last_used_at DESC, created_at DESC`,
    )
    .bind(ownerUserId)
    .all<InstanceRow>();
  return result.results ?? [];
}

export async function mostRecentlyUsedInstance(
  db: D1Database,
  ownerUserId: string,
): Promise<InstanceRow | null> {
  return db
    .prepare(
      `SELECT * FROM instance WHERE owner_user_id = ?
       ORDER BY COALESCE(last_used_at, created_at) DESC, created_at DESC LIMIT 1`,
    )
    .bind(ownerUserId)
    .first<InstanceRow>();
}

export async function insertPending(db: D1Database, row: PendingRow): Promise<void> {
  await db
    .prepare(
      `INSERT INTO oauth_pending (
         state, owner_user_id, instance_id, api_origin, issuer,
         authorization_endpoint, token_endpoint, revocation_endpoint,
         display_name, kind, nonce, code_verifier, redirect_uri, client_id, scope,
         created_at, expires_at
       ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
    )
    .bind(
      row.state,
      row.owner_user_id,
      row.instance_id,
      row.api_origin,
      row.issuer,
      row.authorization_endpoint,
      row.token_endpoint,
      row.revocation_endpoint,
      row.display_name,
      row.kind,
      row.nonce,
      row.code_verifier,
      row.redirect_uri,
      row.client_id,
      row.scope,
      row.created_at,
      row.expires_at,
    )
    .run();
}

export function getPending(db: D1Database, state: string): Promise<PendingRow | null> {
  return db
    .prepare("SELECT * FROM oauth_pending WHERE state = ? LIMIT 1")
    .bind(state)
    .first<PendingRow>();
}

export async function deletePending(db: D1Database, state: string): Promise<void> {
  await db.prepare("DELETE FROM oauth_pending WHERE state = ?").bind(state).run();
}

export async function purgeExpiredPending(db: D1Database, nowMs: number): Promise<void> {
  await db.prepare("DELETE FROM oauth_pending WHERE expires_at <= ?").bind(nowMs).run();
}

export interface ConnectedInstanceInput {
  id: string;
  ownerUserId: string;
  kind: InstanceKind;
  displayName: string;
  apiOrigin: string;
  issuer: string;
  authorizationEndpoint: string;
  tokenEndpoint: string;
  revocationEndpoint: string;
  clientId: string;
  scope: string;
  accessTokenEnc: string;
  accessExpiresAt: number;
  refreshTokenEnc: string;
  now: number;
}

export async function insertConnectedInstance(
  db: D1Database,
  input: ConnectedInstanceInput,
): Promise<void> {
  await db
    .prepare(
      `INSERT INTO instance (
         id, owner_user_id, kind, display_name, api_origin, issuer,
         authorization_endpoint, token_endpoint, revocation_endpoint, client_id,
         scope, status, status_message, access_token_enc, access_expires_at,
         refresh_token_enc, refresh_lease_until, refresh_lease_owner,
         created_at, updated_at, last_used_at
       ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'ok', NULL, ?, ?, ?, NULL, NULL, ?, ?, ?)`,
    )
    .bind(
      input.id,
      input.ownerUserId,
      input.kind,
      input.displayName,
      input.apiOrigin,
      input.issuer,
      input.authorizationEndpoint,
      input.tokenEndpoint,
      input.revocationEndpoint,
      input.clientId,
      input.scope,
      input.accessTokenEnc,
      input.accessExpiresAt,
      input.refreshTokenEnc,
      input.now,
      input.now,
      input.now,
    )
    .run();
}

export async function updateReconnectedInstance(
  db: D1Database,
  input: Omit<ConnectedInstanceInput, "id" | "ownerUserId" | "kind" | "apiOrigin"> & {
    id: string;
    ownerUserId: string;
  },
): Promise<boolean> {
  const result = await db
    .prepare(
      `UPDATE instance SET
         display_name = COALESCE(NULLIF(?, ''), display_name),
         issuer = ?, authorization_endpoint = ?, token_endpoint = ?, revocation_endpoint = ?,
         client_id = ?, scope = ?, status = 'ok', status_message = NULL,
         access_token_enc = ?, access_expires_at = ?, refresh_token_enc = ?,
         refresh_lease_until = NULL, refresh_lease_owner = NULL,
         updated_at = ?, last_used_at = ?
       WHERE id = ? AND owner_user_id = ?`,
    )
    .bind(
      input.displayName,
      input.issuer,
      input.authorizationEndpoint,
      input.tokenEndpoint,
      input.revocationEndpoint,
      input.clientId,
      input.scope,
      input.accessTokenEnc,
      input.accessExpiresAt,
      input.refreshTokenEnc,
      input.now,
      input.now,
      input.id,
      input.ownerUserId,
    )
    .run();
  return (result.meta.changes ?? 0) === 1;
}

export async function disconnectInstanceRow(
  db: D1Database,
  id: string,
  ownerUserId: string,
  nowMs: number,
): Promise<boolean> {
  const result = await db
    .prepare(
      `UPDATE instance SET
         access_token_enc = NULL, access_expires_at = NULL, refresh_token_enc = NULL,
         refresh_lease_until = NULL, refresh_lease_owner = NULL,
         status = 'needs_reconnect', status_message = 'Disconnected', updated_at = ?
       WHERE id = ? AND owner_user_id = ?`,
    )
    .bind(nowMs, id, ownerUserId)
    .run();
  return (result.meta.changes ?? 0) === 1;
}

export async function touchInstanceUsed(
  db: D1Database,
  id: string,
  nowMs: number,
  thresholdMs = 60_000,
): Promise<void> {
  await db
    .prepare(
      `UPDATE instance SET
         last_used_at = CASE WHEN last_used_at IS NULL OR last_used_at < ? THEN ? ELSE last_used_at END,
         status = CASE WHEN status = 'unreachable' THEN 'ok' ELSE status END,
         status_message = CASE WHEN status = 'unreachable' THEN NULL ELSE status_message END,
         updated_at = ?
       WHERE id = ?`,
    )
    .bind(nowMs - thresholdMs, nowMs, nowMs, id)
    .run();
}

export async function markInstanceStatus(
  db: D1Database,
  id: string,
  status: InstanceStatus,
  message: string | null,
  nowMs: number,
): Promise<void> {
  await db
    .prepare("UPDATE instance SET status = ?, status_message = ?, updated_at = ? WHERE id = ?")
    .bind(status, message, nowMs, id)
    .run();
}
