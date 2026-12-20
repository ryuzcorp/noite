// Shared helpers for API route handlers: D1 binding, vault key, JSON body.
import { ConsoleError } from "./errors.ts";
import { importVaultKey } from "./vault.ts";

export function dbFromContext(c: { env: unknown }): D1Database {
  const env = (c.env ?? {}) as Record<string, unknown>;
  const db = env["DB"];
  if (db === undefined || db === null) {
    throw new ConsoleError(500, "database_unavailable", "Console database is unavailable.");
  }
  return db as D1Database;
}

export async function vaultKeyFromContext(c: { env: unknown }): Promise<CryptoKey> {
  const env = (c.env ?? {}) as Record<string, unknown>;
  const raw = env["CONSOLE_VAULT_KEY"];
  if (typeof raw !== "string" || raw.trim() === "") {
    throw new ConsoleError(500, "vault_unconfigured", "Token vault is not configured.");
  }
  try {
    return await importVaultKey(raw);
  } catch {
    throw new ConsoleError(500, "vault_unconfigured", "Token vault key is invalid.");
  }
}

export async function readJsonObject(request: Request): Promise<Record<string, unknown>> {
  let body: unknown;
  try {
    body = await request.json();
  } catch {
    throw new ConsoleError(400, "invalid_request", "Request body must be JSON.");
  }
  if (typeof body !== "object" || body === null || Array.isArray(body)) {
    throw new ConsoleError(400, "invalid_request", "Request body must be a JSON object.");
  }
  return body as Record<string, unknown>;
}

export function requestOrigin(request: Request): string {
  return new URL(request.url).origin;
}
