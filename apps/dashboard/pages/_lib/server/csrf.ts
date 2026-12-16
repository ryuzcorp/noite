// Same-origin CSRF guard: every state-changing console endpoint requires an
// exact Origin match with the console origin and the custom x-noite-console
// header (which a cross-site form cannot set).

import { ConsoleError } from "./errors.ts";

export const CONSOLE_HEADER = "x-noite-console";
export const CONSOLE_HEADER_VALUE = "1";

export function isStateChangingMethod(method: string): boolean {
  const upper = method.toUpperCase();
  return upper !== "GET" && upper !== "HEAD" && upper !== "OPTIONS";
}

/** Every proxy request (including GET/SSE) must carry the console header or
 * be a same-origin fetch; cross-site navigations carry neither. */
export function assertConsoleRequestHeader(request: Request): void {
  const header = request.headers.get(CONSOLE_HEADER);
  const site = request.headers.get("sec-fetch-site");
  if (header !== CONSOLE_HEADER_VALUE && site !== "same-origin") {
    throw new ConsoleError(403, "csrf_failed", "Missing console request header.");
  }
}

export function assertSameOriginCsrf(request: Request, consoleOrigin?: string): void {
  if (!isStateChangingMethod(request.method)) {
    return;
  }
  const expectedOrigin = consoleOrigin ?? new URL(request.url).origin;
  const origin = request.headers.get("origin");
  if (origin === null || origin !== expectedOrigin) {
    throw new ConsoleError(403, "csrf_failed", "Request origin is not allowed.");
  }
  if (request.headers.get(CONSOLE_HEADER) !== CONSOLE_HEADER_VALUE) {
    throw new ConsoleError(403, "csrf_failed", "Missing console request header.");
  }
}
