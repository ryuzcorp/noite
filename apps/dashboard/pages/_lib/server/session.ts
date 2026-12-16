// Console sessions: an HttpOnly host-only cookie whose value is a 32-byte
// random token; D1 stores only its SHA-256 hash. Sessions slide for 7 days
// with at most one write per hour, and never outlive 30 days. `fresh_auth_at`
// records the last passkey-backed instance flow and `fresh_auth_instance_id`
// names the instance it came from; requireFreshAuth enforces a five-minute
// window bound to the instance a destructive action targets.

import { requestLocal } from "void";

import { ConsoleError } from "./errors.ts";
import {
  deleteConsoleSessionById,
  getConsoleSessionWithUser,
  insertConsoleSession,
  touchConsoleSession,
  touchConsoleUser,
} from "./store.ts";
import { randomBase64Url } from "./vault.ts";

export const CONSOLE_SESSION_COOKIE = "__Host-noite_console";
export const SESSION_SLIDING_MS = 7 * 24 * 60 * 60 * 1000;
export const SESSION_ABSOLUTE_MAX_MS = 30 * 24 * 60 * 60 * 1000;
export const SESSION_TOUCH_INTERVAL_MS = 60 * 60 * 1000;
export const FRESH_AUTH_WINDOW_MS = 5 * 60 * 1000;
export const FRESH_AUTH_FUTURE_SKEW_MS = 60_000;

export interface ConsoleSessionUser {
  id: string;
  name: string;
  email: string | null;
}

export interface ConsoleSessionInfo {
  user: ConsoleSessionUser;
  session: {
    id: string;
    createdAt: string;
    expiresAt: string;
    freshAuthAt: string;
    freshAuthInstanceId: string | null;
  };
}

export interface LoadedConsoleSession {
  info: ConsoleSessionInfo;
  /** True when the hourly sliding-expiry write happened on this request. */
  refreshed: boolean;
}

/** Read the cookie value from a Cookie request header. */
export function readCookie(header: string | null, name: string): string | null {
  if (header === null || header === "") {
    return null;
  }
  for (const part of header.split(";")) {
    const separator = part.indexOf("=");
    if (separator === -1) {
      continue;
    }
    if (part.slice(0, separator).trim() === name) {
      return part.slice(separator + 1).trim();
    }
  }
  return null;
}

export function sessionCookie(token: string): string {
  return `${CONSOLE_SESSION_COOKIE}=${token}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=${Math.floor(SESSION_SLIDING_MS / 1000)}`;
}

export function clearSessionCookie(): string {
  return `${CONSOLE_SESSION_COOKIE}=; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT`;
}

export function readSessionCookie(request: Request): string | null {
  return readCookie(request.headers.get("cookie"), CONSOLE_SESSION_COOKIE);
}

export async function hashSessionToken(token: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(token));
  let hex = "";
  for (const byte of new Uint8Array(digest)) {
    hex += byte.toString(16).padStart(2, "0");
  }
  return hex;
}

const sessionLocal = requestLocal<ConsoleSessionInfo | null>(() => null);

/** Store the resolved session for the remainder of this request. */
export function setConsoleSession(session: ConsoleSessionInfo | null): void {
  sessionLocal.set(session);
}

/** The signed-in console session for this request, or null. */
export function currentConsoleSession(): ConsoleSessionInfo | null {
  try {
    return sessionLocal.get();
  } catch {
    return null;
  }
}

export function requireConsoleSession(): ConsoleSessionInfo {
  const current = currentConsoleSession();
  if (current === null) {
    throw new ConsoleError(401, "unauthenticated", "Sign in to the console first.");
  }
  return current;
}

function isFreshAuthTime(session: ConsoleSessionInfo, nowMs = Date.now()): boolean {
  const freshAt = Date.parse(session.session.freshAuthAt);
  if (!Number.isFinite(freshAt)) {
    return false;
  }
  if (freshAt - nowMs > FRESH_AUTH_FUTURE_SKEW_MS) {
    return false;
  }
  return nowMs - freshAt < FRESH_AUTH_WINDOW_MS;
}

function freshAuthRequired(): ConsoleError {
  return new ConsoleError(
    403,
    "fresh_auth_required",
    "Verify with your passkey on the instance to perform this action.",
  );
}

/** Require a passkey-backed instance assertion within the last five minutes,
 * bound to the instance the action targets. */
export function requireFreshAuth(instanceId: string): ConsoleSessionInfo {
  const current = requireConsoleSession();
  if (
    !isFreshAuthTime(current) ||
    current.session.freshAuthInstanceId === null ||
    current.session.freshAuthInstanceId !== instanceId
  ) {
    throw freshAuthRequired();
  }
  return current;
}

/** Require fresh auth from any of the allowed sign-in instances. */
export function requireFreshAuthAny(instanceIds: readonly string[]): ConsoleSessionInfo {
  const current = requireConsoleSession();
  const from = current.session.freshAuthInstanceId;
  if (!isFreshAuthTime(current) || from === null || !instanceIds.includes(from)) {
    throw freshAuthRequired();
  }
  return current;
}

function sessionInfoFromRow(row: {
  session_id: string;
  session_created_at: number;
  session_expires_at: number;
  session_last_seen_at?: number;
  fresh_auth_at: number;
  fresh_auth_instance_id: string | null;
  user_id: string;
  display_name: string;
  email: string | null;
}): ConsoleSessionInfo {
  return {
    user: {
      id: row.user_id,
      name: row.display_name,
      email: row.email,
    },
    session: {
      id: row.session_id,
      createdAt: new Date(row.session_created_at).toISOString(),
      expiresAt: new Date(row.session_expires_at).toISOString(),
      freshAuthAt: new Date(row.fresh_auth_at).toISOString(),
      freshAuthInstanceId: row.fresh_auth_instance_id ?? null,
    },
  };
}

/**
 * Resolve a session cookie value. Expired/too-old sessions are deleted; a
 * live session older than the hourly touch interval is slid forward (never
 * past the 30-day absolute cap).
 */
export async function loadConsoleSession(
  db: D1Database,
  token: string,
  nowMs: number,
): Promise<LoadedConsoleSession | null> {
  if (token === "") {
    return null;
  }
  const tokenHash = await hashSessionToken(token);
  const row = await getConsoleSessionWithUser(db, tokenHash);
  if (row === null) {
    return null;
  }
  const absoluteMaxAt = row.session_created_at + SESSION_ABSOLUTE_MAX_MS;
  if (nowMs >= absoluteMaxAt || nowMs >= row.session_expires_at) {
    await deleteConsoleSessionById(db, row.session_id).catch(() => {});
    return null;
  }
  let expiresAt = row.session_expires_at;
  let lastSeenAt = row.session_last_seen_at;
  let refreshed = false;
  if (nowMs - row.session_last_seen_at >= SESSION_TOUCH_INTERVAL_MS) {
    expiresAt = Math.min(nowMs + SESSION_SLIDING_MS, absoluteMaxAt);
    lastSeenAt = nowMs;
    refreshed = true;
    await touchConsoleSession(db, row.session_id, lastSeenAt, expiresAt);
    await touchConsoleUser(db, row.user_id, nowMs).catch(() => {});
  }
  return {
    info: sessionInfoFromRow({
      ...row,
      session_expires_at: expiresAt,
      session_last_seen_at: lastSeenAt,
    }),
    refreshed,
  };
}

export interface CreatedConsoleSession {
  token: string;
  info: ConsoleSessionInfo;
}

export async function createConsoleSession(
  db: D1Database,
  userId: string,
  nowMs: number,
  options: { freshAuthAt?: number; freshAuthInstanceId?: string | null } = {},
): Promise<CreatedConsoleSession> {
  const token = randomBase64Url(32);
  const tokenHash = await hashSessionToken(token);
  const id = crypto.randomUUID();
  const freshAuthAt = options.freshAuthAt ?? nowMs;
  const expiresAt = Math.min(nowMs + SESSION_SLIDING_MS, nowMs + SESSION_ABSOLUTE_MAX_MS);
  await insertConsoleSession(db, {
    id,
    tokenHash,
    userId,
    createdAt: nowMs,
    freshAuthAt,
    freshAuthInstanceId: options.freshAuthInstanceId ?? null,
    lastSeenAt: nowMs,
    expiresAt,
  });
  const loaded = await getConsoleSessionWithUser(db, tokenHash);
  if (loaded === null) {
    throw new ConsoleError(500, "session_failed", "Could not create the console session.");
  }
  return { token, info: sessionInfoFromRow(loaded) };
}

/** Mark a session as freshly authenticated after an instance step-up. */
export async function markSessionFresh(
  db: D1Database,
  sessionId: string,
  userId: string,
  nowMs: number,
  instanceId: string,
): Promise<void> {
  const result = await db
    .prepare(
      `UPDATE console_session
       SET fresh_auth_at = ?, fresh_auth_instance_id = ?, last_seen_at = ?
       WHERE id = ? AND user_id = ?`,
    )
    .bind(nowMs, instanceId, nowMs, sessionId, userId)
    .run();
  if ((result.meta.changes ?? 0) !== 1) {
    throw new ConsoleError(
      401,
      "unauthenticated",
      "Your console session has ended. Sign in again.",
    );
  }
  await touchConsoleUser(db, userId, nowMs).catch(() => {});
}

export async function deleteSessionByToken(db: D1Database, token: string): Promise<void> {
  if (token === "") {
    return;
  }
  const tokenHash = await hashSessionToken(token);
  const row = await getConsoleSessionWithUser(db, tokenHash);
  if (row !== null) {
    await deleteConsoleSessionById(db, row.session_id);
  }
}
