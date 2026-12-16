// Console account roles, invitations, and the post-bootstrap signup gate.
// Invitation tokens are random 32-byte values shown once to the admin; only
// their SHA-256 hash is stored in D1. Open registration is off by default and
// lives in console_meta under `open_registration` ("1" when enabled).

import type { AccountRole } from "../console.ts";
import { BootstrapRefused, normalizeEmail, type RegistrationContext } from "./bootstrap.ts";
import { ConsoleError } from "./errors.ts";

export const OPEN_REGISTRATION_KEY = "open_registration";
export const INVITATION_TTL_MS = 7 * 24 * 60 * 60 * 1000;

export interface PublicConsoleAccount {
  id: string;
  name: string;
  email: string;
  role: AccountRole;
  createdAt: number;
}

export interface PublicConsoleInvitation {
  id: string;
  email: string;
  role: AccountRole;
  createdAt: number;
  expiresAt: number;
}

export interface ConsoleAccountsOverview {
  accounts: PublicConsoleAccount[];
  invitations: PublicConsoleInvitation[];
  openRegistration: boolean;
}

interface InvitationRow {
  id: string;
  email: string;
  role: string;
  created_at: number;
  expires_at: number;
}

export function parseAccountRole(raw: unknown): AccountRole | null {
  return raw === "admin" || raw === "member" ? raw : null;
}

function roleOf(raw: unknown): AccountRole {
  return raw === "admin" ? "admin" : "member";
}

function bytesToHex(bytes: Uint8Array): string {
  let out = "";
  for (const byte of bytes) {
    out += byte.toString(16).padStart(2, "0");
  }
  return out;
}

function randomInvitationToken(): string {
  const bytes = new Uint8Array(32);
  crypto.getRandomValues(bytes);
  return bytesToHex(bytes);
}

/** SHA-256 hex digest of an invitation token (the only form stored in D1). */
export async function hashInvitationToken(token: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(token));
  return bytesToHex(new Uint8Array(digest));
}

export async function isOpenRegistrationEnabled(db: D1Database): Promise<boolean> {
  const row = await db
    .prepare("SELECT value FROM console_meta WHERE key = ? LIMIT 1")
    .bind(OPEN_REGISTRATION_KEY)
    .first<{ value: string }>();
  return row?.value === "1";
}

export async function setOpenRegistrationEnabled(db: D1Database, enabled: boolean): Promise<void> {
  await db
    .prepare(
      `INSERT INTO console_meta (key, value) VALUES (?, ?)
       ON CONFLICT(key) DO UPDATE SET value = excluded.value`,
    )
    .bind(OPEN_REGISTRATION_KEY, enabled ? "1" : "0")
    .run();
}

export async function createInvitation(
  db: D1Database,
  input: {
    email: unknown;
    role: unknown;
    invitedByUserId: string;
    now?: number;
  },
): Promise<{ invitation: PublicConsoleInvitation; token: string }> {
  const email = normalizeEmail(input.email);
  if (email === null) {
    throw new ConsoleError(400, "invalid_email", "Enter a valid email address.");
  }
  const role = parseAccountRole(input.role ?? "member");
  if (role === null) {
    throw new ConsoleError(400, "invalid_role", "Role must be admin or member.");
  }
  const now = input.now ?? Date.now();
  const token = randomInvitationToken();
  const tokenHash = await hashInvitationToken(token);
  const id = crypto.randomUUID();
  const expiresAt = now + INVITATION_TTL_MS;
  await db
    .prepare(
      `INSERT INTO console_invitation (
         id, email, role, token_hash, invited_by_user_id, created_at, expires_at, accepted_at
       ) VALUES (?, ?, ?, ?, ?, ?, ?, NULL)`,
    )
    .bind(id, email, role, tokenHash, input.invitedByUserId, now, expiresAt)
    .run();
  return {
    invitation: { id, email, role, createdAt: now, expiresAt },
    token,
  };
}

export async function listConsoleAccounts(
  db: D1Database,
  now = Date.now(),
): Promise<ConsoleAccountsOverview> {
  const userRows = await db
    .prepare(
      `SELECT id, name, email, role, createdAt FROM user
       ORDER BY createdAt ASC, id ASC`,
    )
    .all<{
      id: string;
      name: string;
      email: string;
      role: string | null;
      createdAt: number;
    }>();
  const invitationRows = await db
    .prepare(
      `SELECT id, email, role, created_at, expires_at FROM console_invitation
       WHERE accepted_at IS NULL AND expires_at > ?
       ORDER BY created_at DESC, id ASC`,
    )
    .bind(now)
    .all<InvitationRow>();
  return {
    accounts: (userRows.results ?? []).map((row) => ({
      id: row.id,
      name: row.name,
      email: row.email,
      role: roleOf(row.role),
      createdAt: Number(row.createdAt ?? 0),
    })),
    invitations: (invitationRows.results ?? []).map((row) => ({
      id: row.id,
      email: row.email,
      role: roleOf(row.role),
      createdAt: Number(row.created_at),
      expiresAt: Number(row.expires_at),
    })),
    openRegistration: await isOpenRegistrationEnabled(db),
  };
}

export async function revokeInvitation(db: D1Database, id: string): Promise<boolean> {
  const result = await db
    .prepare("DELETE FROM console_invitation WHERE id = ? AND accepted_at IS NULL")
    .bind(id)
    .run();
  return (result.meta.changes ?? 0) === 1;
}

async function pendingInvitationFor(
  db: D1Database,
  inviteToken: string,
  email: string,
  now: number,
): Promise<InvitationRow | null> {
  const tokenHash = await hashInvitationToken(inviteToken);
  return db
    .prepare(
      `SELECT id, email, role, created_at, expires_at FROM console_invitation
       WHERE token_hash = ? AND email = ? AND accepted_at IS NULL AND expires_at > ?
       LIMIT 1`,
    )
    .bind(tokenHash, email, now)
    .first<InvitationRow>();
}

/** Validate a signup before issuing WebAuthn options (no state change). */
export async function assertSignupAllowed(
  db: D1Database,
  context: RegistrationContext,
  now = Date.now(),
): Promise<void> {
  if (context.inviteToken !== "") {
    const invitation = await pendingInvitationFor(db, context.inviteToken, context.email, now);
    if (invitation !== null) {
      return;
    }
    if (await isOpenRegistrationEnabled(db)) {
      return;
    }
    throw new BootstrapRefused(
      "invalid_invitation",
      "This invitation is invalid, expired, or already used.",
    );
  }
  if (await isOpenRegistrationEnabled(db)) {
    return;
  }
  throw new BootstrapRefused(
    "signup_closed",
    "Sign-up is closed. Ask a console admin for an invitation.",
  );
}

/**
 * Atomically claim the signup right (accepting an invitation row once, or
 * confirming open registration) and return the role for the new account.
 * `release` undoes the claim if user creation fails.
 */
export async function claimSignup(
  db: D1Database,
  context: RegistrationContext,
  now = Date.now(),
): Promise<{ role: AccountRole; release: () => Promise<void> }> {
  if (context.inviteToken !== "") {
    const invitation = await pendingInvitationFor(db, context.inviteToken, context.email, now);
    if (invitation === null) {
      if (await isOpenRegistrationEnabled(db)) {
        return { role: "member", release: async () => {} };
      }
      throw new BootstrapRefused(
        "invalid_invitation",
        "This invitation is invalid, expired, or already used.",
      );
    }
    const result = await db
      .prepare(
        `UPDATE console_invitation SET accepted_at = ?
         WHERE id = ? AND accepted_at IS NULL AND expires_at > ?`,
      )
      .bind(now, invitation.id, now)
      .run();
    if ((result.meta.changes ?? 0) !== 1) {
      throw new BootstrapRefused(
        "invalid_invitation",
        "This invitation is invalid, expired, or already used.",
      );
    }
    return {
      role: roleOf(invitation.role),
      release: async () => {
        await db
          .prepare(
            "UPDATE console_invitation SET accepted_at = NULL WHERE id = ? AND accepted_at = ?",
          )
          .bind(invitation.id, now)
          .run()
          .catch(() => {});
      },
    };
  }
  if (!(await isOpenRegistrationEnabled(db))) {
    throw new BootstrapRefused(
      "signup_closed",
      "Sign-up is closed. Ask a console admin for an invitation.",
    );
  }
  return { role: "member", release: async () => {} };
}
