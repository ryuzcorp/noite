// D1 access for console users, sessions, the instance registry and pending
// OAuth rows. Every query is parameterized; token columns never leave the
// server except through the refresh path.

export type InstanceKind = "connected" | "managed";
export type InstanceStatus = "ok" | "needs_reconnect" | "unreachable";
export type PendingMode = "signin" | "connect" | "reconnect" | "stepup";

export interface ConsoleUserRow {
  id: string;
  display_name: string;
  email: string | null;
  created_at: number;
  last_seen_at: number;
}

export interface ConsoleSessionRow {
  id: string;
  token_hash: string;
  user_id: string;
  created_at: number;
  fresh_auth_at: number;
  fresh_auth_instance_id: string | null;
  last_seen_at: number;
  expires_at: number;
}

export interface ConsoleSessionWithUser {
  session_id: string;
  session_created_at: number;
  session_expires_at: number;
  session_last_seen_at: number;
  fresh_auth_at: number;
  fresh_auth_instance_id: string | null;
  user_id: string;
  display_name: string;
  email: string | null;
}

export interface InstanceRow {
  id: string;
  owner_user_id: string;
  principal_id: string;
  signin_enabled: number;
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
  owner_user_id: string | null;
  mode: PendingMode;
  return_to: string | null;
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
  signinEnabled: boolean;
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
    signinEnabled: row.signin_enabled === 1,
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

// --- Console users -----------------------------------------------------------

export async function getConsoleUser(db: D1Database, id: string): Promise<ConsoleUserRow | null> {
  return db
    .prepare("SELECT * FROM console_user WHERE id = ? LIMIT 1")
    .bind(id)
    .first<ConsoleUserRow>();
}

function consoleUserInsertStatement(
  db: D1Database,
  row: Pick<ConsoleUserRow, "id" | "display_name" | "email" | "created_at" | "last_seen_at">,
): D1PreparedStatement {
  return db
    .prepare(
      `INSERT INTO console_user (id, display_name, email, created_at, last_seen_at)
       VALUES (?, ?, ?, ?, ?)`,
    )
    .bind(row.id, row.display_name, row.email, row.created_at, row.last_seen_at);
}

export async function insertConsoleUser(
  db: D1Database,
  row: Pick<ConsoleUserRow, "id" | "display_name" | "email" | "created_at" | "last_seen_at">,
): Promise<void> {
  await consoleUserInsertStatement(db, row).run();
}

export async function touchConsoleUser(db: D1Database, id: string, nowMs: number): Promise<void> {
  await db.prepare("UPDATE console_user SET last_seen_at = ? WHERE id = ?").bind(nowMs, id).run();
}

/** Delete a console account and everything it owns. */
export async function deleteConsoleUser(
  db: D1Database,
  userId: string,
  instanceId: string | null = null,
): Promise<void> {
  const statements = [
    db
      .prepare(
        "DELETE FROM oauth_pending WHERE owner_user_id = ? OR (instance_id IS NOT NULL AND instance_id = ?)",
      )
      .bind(userId, instanceId),
    db.prepare("DELETE FROM console_session WHERE user_id = ?").bind(userId),
    db.prepare("DELETE FROM instance WHERE owner_user_id = ?").bind(userId),
    db.prepare("DELETE FROM console_user WHERE id = ?").bind(userId),
  ];
  await db.batch(statements);
}

// --- Console sessions --------------------------------------------------------

export async function insertConsoleSession(
  db: D1Database,
  row: {
    id: string;
    tokenHash: string;
    userId: string;
    createdAt: number;
    freshAuthAt: number;
    freshAuthInstanceId: string | null;
    lastSeenAt: number;
    expiresAt: number;
  },
): Promise<void> {
  await db
    .prepare(
      `INSERT INTO console_session (id, token_hash, user_id, created_at, fresh_auth_at, fresh_auth_instance_id, last_seen_at, expires_at)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?)`,
    )
    .bind(
      row.id,
      row.tokenHash,
      row.userId,
      row.createdAt,
      row.freshAuthAt,
      row.freshAuthInstanceId,
      row.lastSeenAt,
      row.expiresAt,
    )
    .run();
}

export async function getConsoleSessionWithUser(
  db: D1Database,
  tokenHash: string,
): Promise<ConsoleSessionWithUser | null> {
  return db
    .prepare(
      `SELECT s.id AS session_id, s.created_at AS session_created_at,
              s.expires_at AS session_expires_at, s.last_seen_at AS session_last_seen_at,
              s.fresh_auth_at AS fresh_auth_at, s.fresh_auth_instance_id AS fresh_auth_instance_id,
              s.user_id AS user_id, u.display_name AS display_name, u.email AS email
       FROM console_session s
       JOIN console_user u ON u.id = s.user_id
       WHERE s.token_hash = ?
       LIMIT 1`,
    )
    .bind(tokenHash)
    .first<ConsoleSessionWithUser>();
}

export async function touchConsoleSession(
  db: D1Database,
  id: string,
  lastSeenAt: number,
  expiresAt: number,
): Promise<void> {
  await db
    .prepare("UPDATE console_session SET last_seen_at = ?, expires_at = ? WHERE id = ?")
    .bind(lastSeenAt, expiresAt, id)
    .run();
}

export async function deleteConsoleSessionById(db: D1Database, id: string): Promise<void> {
  await db.prepare("DELETE FROM console_session WHERE id = ?").bind(id).run();
}

// --- Instances ---------------------------------------------------------------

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

export function getInstanceByOriginPrincipal(
  db: D1Database,
  apiOrigin: string,
  principalId: string,
): Promise<InstanceRow | null> {
  return db
    .prepare("SELECT * FROM instance WHERE api_origin = ? AND principal_id = ? LIMIT 1")
    .bind(apiOrigin, principalId)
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
         state, owner_user_id, mode, return_to, instance_id, api_origin, issuer,
         authorization_endpoint, token_endpoint, revocation_endpoint,
         display_name, kind, nonce, code_verifier, redirect_uri, client_id, scope,
         created_at, expires_at
       ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
    )
    .bind(
      row.state,
      row.owner_user_id,
      row.mode,
      row.return_to,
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
  principalId: string;
  signinEnabled?: boolean;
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

function connectedInstanceInsertStatement(
  db: D1Database,
  input: ConnectedInstanceInput,
): D1PreparedStatement {
  return db
    .prepare(
      `INSERT INTO instance (
         id, owner_user_id, principal_id, signin_enabled, kind, display_name, api_origin, issuer,
         authorization_endpoint, token_endpoint, revocation_endpoint, client_id,
         scope, status, status_message, access_token_enc, access_expires_at,
         refresh_token_enc, refresh_lease_until, refresh_lease_owner,
         created_at, updated_at, last_used_at
       ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'ok', NULL, ?, ?, ?, NULL, NULL, ?, ?, ?)`,
    )
    .bind(
      input.id,
      input.ownerUserId,
      input.principalId,
      input.signinEnabled === true ? 1 : 0,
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
    );
}

export async function insertConnectedInstance(
  db: D1Database,
  input: ConnectedInstanceInput,
): Promise<void> {
  await connectedInstanceInsertStatement(db, input).run();
}

/** Insert the first console user and its sign-in instance in one transaction. */
export async function insertUserAndInstance(
  db: D1Database,
  user: Pick<ConsoleUserRow, "id" | "display_name" | "email" | "created_at" | "last_seen_at">,
  instance: ConnectedInstanceInput,
): Promise<void> {
  await db.batch([
    consoleUserInsertStatement(db, user),
    connectedInstanceInsertStatement(db, instance),
  ]);
}

export async function updateReconnectedInstance(
  db: D1Database,
  input: Omit<
    ConnectedInstanceInput,
    "id" | "ownerUserId" | "kind" | "apiOrigin" | "principalId"
  > & {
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

export async function deleteInstanceRow(
  db: D1Database,
  id: string,
  ownerUserId: string,
): Promise<boolean> {
  const results = await db.batch([
    db
      .prepare("DELETE FROM oauth_pending WHERE owner_user_id = ? AND instance_id = ?")
      .bind(ownerUserId, id),
    db.prepare("DELETE FROM instance WHERE id = ? AND owner_user_id = ?").bind(id, ownerUserId),
  ]);
  return (results[1]?.meta.changes ?? 0) === 1;
}

export async function setInstanceSigninEnabled(
  db: D1Database,
  id: string,
  ownerUserId: string,
  enabled: boolean,
  nowMs: number,
): Promise<boolean> {
  const result = await db
    .prepare(
      `UPDATE instance SET signin_enabled = ?, updated_at = ?
       WHERE id = ? AND owner_user_id = ?`,
    )
    .bind(enabled ? 1 : 0, nowMs, id, ownerUserId)
    .run();
  return (result.meta.changes ?? 0) === 1;
}

export async function updateInstanceDisplayName(
  db: D1Database,
  id: string,
  ownerUserId: string,
  displayName: string,
  nowMs: number,
): Promise<InstanceRow | null> {
  const result = await db
    .prepare(
      `UPDATE instance SET display_name = ?, updated_at = ?
       WHERE id = ? AND owner_user_id = ?`,
    )
    .bind(displayName, nowMs, id, ownerUserId)
    .run();
  if ((result.meta.changes ?? 0) !== 1) {
    return null;
  }
  return getInstance(db, id);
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
