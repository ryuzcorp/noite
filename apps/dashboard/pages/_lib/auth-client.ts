// Console passkey auth client (same-origin /api/auth). Every request carries
// the console CSRF header; cookies are HttpOnly and set by the server.
import { passkeyClient } from "@better-auth/passkey/client";
import { createAuthClient } from "void/client";

import { CONSOLE_HEADER, consoleFetch } from "./console.ts";

export class PasskeyRequestError extends Error {
  readonly code: string;
  readonly status: number;
  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = "PasskeyRequestError";
    this.code = code;
    this.status = status;
  }
}

async function readPasskeyError(
  response: Response,
  fallback: string,
): Promise<PasskeyRequestError> {
  let code = "passkey_request_failed";
  let message = fallback;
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
  return new PasskeyRequestError(response.status, code, message);
}

export const authClient = createAuthClient({
  basePath: "/api/auth",
  plugins: [passkeyClient()],
  fetchOptions: {
    credentials: "include",
    headers: { [CONSOLE_HEADER]: "1" },
  },
});

/** Re-run passkey sign-in to satisfy requireFreshAuth (new 5-minute session). */
export async function stepUpWithPasskey(): Promise<{ ok: true } | { ok: false; message: string }> {
  const result = await authClient.signIn.passkey();
  if (result.data) {
    return { ok: true };
  }
  return {
    ok: false,
    message: result.error?.message ?? "Passkey verification failed.",
  };
}

export interface PasskeySummary {
  id: string;
  name?: string | null;
  createdAt?: string | number | null;
  backedUp?: boolean;
  deviceType?: string;
}

export async function listPasskeys(): Promise<PasskeySummary[]> {
  const response = await consoleFetch("/api/auth/passkey/list-user-passkeys", { method: "GET" });
  if (!response.ok) {
    throw await readPasskeyError(response, `Passkeys answered ${response.status}.`);
  }
  const rows = (await response.json()) as PasskeySummary[];
  return Array.isArray(rows) ? rows : [];
}

export async function deletePasskey(id: string): Promise<void> {
  const response = await consoleFetch("/api/auth/passkey/delete-passkey", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ id }),
  });
  if (!response.ok) {
    throw await readPasskeyError(response, `Could not delete the passkey (${response.status}).`);
  }
}

export async function signOutConsole(): Promise<void> {
  const response = await consoleFetch("/api/auth/sign-out", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: "{}",
  });
  if (!response.ok) {
    throw await readPasskeyError(response, `Sign-out answered ${response.status}.`);
  }
}
