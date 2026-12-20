// Console origin pinning: production pins the public console origin with
// CONSOLE_ORIGIN instead of trusting the request URL; loopback development
// targets are allowed only when CONSOLE_DEV=1.

import { isLoopbackOrigin } from "./origins.ts";

function trimSlash(value: string): string {
  return value.endsWith("/") ? value.slice(0, -1) : value;
}

/** The configured console origin, or null when unset/blank. */
export function configuredConsoleOrigin(env: unknown): string | null {
  const record = (env ?? {}) as Record<string, unknown>;
  const raw = record["CONSOLE_ORIGIN"];
  if (typeof raw !== "string" || raw.trim() === "") {
    return null;
  }
  return trimSlash(raw.trim());
}

/** Pin CSRF, cookies and redirect URIs to CONSOLE_ORIGIN when set. */
export function consoleOriginFor(request: Request, env?: unknown): string {
  return configuredConsoleOrigin(env) ?? new URL(request.url).origin;
}

/** Loopback connect targets are allowed only for a loopback console origin
 * explicitly running with CONSOLE_DEV=1. */
export function allowsLoopbackTargets(consoleOrigin: string, env?: unknown): boolean {
  const record = (env ?? {}) as Record<string, unknown>;
  return record["CONSOLE_DEV"] === "1" && isLoopbackOrigin(consoleOrigin);
}
