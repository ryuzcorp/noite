// Browser client for the console-admin account routes (/api/console/*). Every
// request goes through consoleFetch() so it carries the same-origin cookie and
// CSRF header; the server enforces the admin role.

import { consoleFetch, type AccountRole } from "./console.ts";

export interface ConsoleAccount {
  id: string;
  name: string;
  email: string;
  role: AccountRole;
  createdAt: number;
}

export interface ConsoleInvitation {
  id: string;
  email: string;
  role: AccountRole;
  createdAt: number;
  expiresAt: number;
}

export interface ConsoleAccountsOverview {
  accounts: readonly ConsoleAccount[];
  invitations: readonly ConsoleInvitation[];
  openRegistration: boolean;
}

export class ConsoleAdminError extends Error {
  readonly status: number;
  readonly code: string;
  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = "ConsoleAdminError";
    this.code = code;
    this.status = status;
  }
}

async function adminRequest<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers);
  if (init.body !== undefined) {
    headers.set("content-type", "application/json");
  }
  const response = await consoleFetch(path, { ...init, headers });
  if (!response.ok) {
    let code = "request_failed";
    let message = `Request answered ${response.status}.`;
    try {
      const body = (await response.json()) as { code?: unknown; message?: unknown };
      if (typeof body.code === "string" && body.code !== "") {
        code = body.code;
      }
      if (typeof body.message === "string" && body.message !== "") {
        message = body.message;
      }
    } catch {
      // Keep the fallback message for non-JSON errors.
    }
    throw new ConsoleAdminError(response.status, code, message);
  }
  return (await response.json()) as T;
}

export function listConsoleAccounts(): Promise<ConsoleAccountsOverview> {
  return adminRequest<ConsoleAccountsOverview>("/api/console/accounts", { method: "GET" });
}

export async function inviteConsoleAccount(
  email: string,
  role: AccountRole,
): Promise<{ invitation: ConsoleInvitation; inviteUrl: string }> {
  return adminRequest<{ invitation: ConsoleInvitation; inviteUrl: string }>(
    "/api/console/invitations",
    {
      method: "POST",
      body: JSON.stringify({ email, role }),
    },
  );
}

export async function revokeConsoleInvitation(id: string): Promise<void> {
  await adminRequest<{ revoked: boolean }>(`/api/console/invitations/${encodeURIComponent(id)}`, {
    method: "DELETE",
  });
}

export async function setConsoleOpenRegistration(enabled: boolean): Promise<boolean> {
  const data = await adminRequest<{ openRegistration: boolean }>("/api/console/open-registration", {
    method: "POST",
    body: JSON.stringify({ enabled }),
  });
  return data.openRegistration === true;
}
