// Console session helpers. requireFreshAuth enforces a passkey assertion
// within the last five minutes (session.createdAt is set by the passkey
// verification that created the session; a step-up re-runs passkey sign-in
// and therefore starts a new session). requireConsoleAdmin enforces the
// better-auth user `role` field for console account administration.

import { getSession } from "void/auth";

import type { AccountRole } from "../console.ts";
import { ConsoleError } from "./errors.ts";

export const FRESH_AUTH_WINDOW_MS = 5 * 60 * 1000;
export const SESSION_ABSOLUTE_MAX_MS = 30 * 24 * 60 * 60 * 1000;

export interface ConsoleSessionUser {
  id: string;
  email: string;
  name: string;
  role: AccountRole;
}

export interface ConsoleSessionInfo {
  user: ConsoleSessionUser;
  session: {
    id: string;
    createdAt: string;
    expiresAt: string;
  };
}

export function currentConsoleSession(): ConsoleSessionInfo | null {
  const state = getSession();
  if (state === null || state.user === undefined || state.session === undefined) {
    return null;
  }
  const createdAtMs = new Date(state.session.createdAt).getTime();
  const expiresAtMs = new Date(state.session.expiresAt).getTime();
  if (!Number.isFinite(createdAtMs) || Date.now() - createdAtMs >= SESSION_ABSOLUTE_MAX_MS) {
    return null;
  }
  const rawRole = (state.user as { role?: unknown }).role;
  const role: AccountRole = rawRole === "admin" ? "admin" : "member";
  return {
    user: {
      id: state.user.id,
      email: state.user.email,
      name: state.user.name,
      role,
    },
    session: {
      id: state.session.id,
      createdAt: new Date(createdAtMs).toISOString(),
      expiresAt: new Date(Number.isFinite(expiresAtMs) ? expiresAtMs : createdAtMs).toISOString(),
    },
  };
}

export function requireConsoleSession(): ConsoleSessionInfo {
  const current = currentConsoleSession();
  if (current === null) {
    throw new ConsoleError(401, "unauthenticated", "Sign in to the console first.");
  }
  return current;
}

/** Require the signed-in console account to have the admin role. */
export function requireConsoleAdmin(): ConsoleSessionInfo {
  const current = requireConsoleSession();
  if (current.user.role !== "admin") {
    throw new ConsoleError(403, "admin_required", "Console admin role required.");
  }
  return current;
}

/** Require a passkey assertion within the last five minutes. */
export function requireFreshAuth(): ConsoleSessionInfo {
  const current = requireConsoleSession();
  const createdAt = Date.parse(current.session.createdAt);
  if (!Number.isFinite(createdAt) || Date.now() - createdAt >= FRESH_AUTH_WINDOW_MS) {
    throw new ConsoleError(
      403,
      "fresh_auth_required",
      "Verify with your passkey to perform this action.",
    );
  }
  return current;
}
