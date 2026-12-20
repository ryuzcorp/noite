// Shared runner transport: same-origin proxy calls with the console session
// cookie (the browser never sees runner tokens), error mapping, and SSE
// stream parsing. Per-context endpoint functions live in each context's
// `client.ts`; this module stays transport-only.
import { consoleFetch } from "../../_console/console.ts";
import { isFreshAuthRequired } from "../../_server/destructive-routes.ts";
import { withFreshAuth } from "../../_console/step-up.ts";
import type { OAuthError, RunnerErrorBody } from "./api.ts";
export const API_TIMEOUT_MS = 30_000;

/** Map an `/api/v1/...` path onto the same-origin proxy base `/api/i/<id>`. */
export function proxyUrl(proxyBase: string, path: string): string {
  const suffix = path.startsWith("/api/v1") ? path.slice("/api/v1".length) : path;
  const base = proxyBase.endsWith("/") ? proxyBase.slice(0, -1) : proxyBase;
  if (suffix === "") {
    return base;
  }
  return `${base}${suffix.startsWith("/") ? suffix : `/${suffix}`}`;
}

export class RunnerError extends Error {
  readonly code: string;
  readonly status: number;
  /** Milliseconds from the `Retry-After` response header, if the runner sent one. */
  readonly retryAfterMs: number | null;
  constructor(status: number, code: string, message: string, retryAfterMs: number | null = null) {
    super(message);
    this.name = "RunnerError";
    this.code = code;
    this.status = status;
    this.retryAfterMs = retryAfterMs;
  }
}

/** The runner sheds load with 503 + `Retry-After: <seconds>` (data
 * `transfer_busy`/`mutation_busy`); an HTTP date answers the same way. */
export function retryAfterMs(header: string | null): number | null {
  if (header === null || header.trim() === "") {
    return null;
  }
  const seconds = Number(header);
  if (Number.isFinite(seconds)) {
    return Math.max(0, Math.floor(seconds * 1000));
  }
  const at = Date.parse(header);
  if (!Number.isNaN(at)) {
    return Math.max(0, at - Date.now());
  }
  return null;
}

/** Map a failed runner response to a RunnerError (`{code,message}` or OAuth shape). */
export async function readError(res: Response): Promise<RunnerError> {
  const text = await res.text().catch(() => "");
  const retryMs = retryAfterMs(res.headers.get("retry-after"));
  try {
    const body = JSON.parse(text) as Partial<RunnerErrorBody & OAuthError>;
    if (typeof body.error === "string") {
      // OAuth shape (pairing endpoint): `invalid_grant` and friends.
      return new RunnerError(
        res.status,
        body.error,
        typeof body.error_description === "string" ? body.error_description : body.error,
        retryMs,
      );
    }
    if (typeof body.code === "string" && typeof body.message === "string") {
      return new RunnerError(res.status, body.code, body.message, retryMs);
    }
  } catch {
    // Falls through to the generic mapping below.
  }
  if (res.status === 404 && text.trim() === "") {
    // Some reads (table lists on missing databases) answer 404 with no
    // body: name it instead of surfacing a bare "Runner answered 404."
    return new RunnerError(
      res.status,
      "not_found",
      "Not found — a preview target with no deploy yet reads as not found.",
      retryMs,
    );
  }
  return new RunnerError(res.status, "http_error", `Runner answered ${res.status}.`, retryMs);
}

export interface CallOptions {
  method?: string;
  body?: unknown;
  signal?: AbortSignal;
  /** Per-call timeout when no `signal` is given (default API_TIMEOUT_MS). */
  timeoutMs?: number;
}

function proxyInstanceId(proxyBase: string): string | undefined {
  const match = /^\/api\/i\/([^/?#]+)/u.exec(proxyBase);
  if (match === null || match[1] === undefined) {
    return undefined;
  }
  try {
    return decodeURIComponent(match[1]);
  } catch {
    return undefined;
  }
}

/** JSON call through the console proxy. Routes on the fresh-auth list
 * (`destructive-routes.ts`) prompt for a passkey on `fresh_auth_required`
 * and retry once, so every page gets step-up without wiring it. */
export function callRunner<T>(
  proxyBase: string,
  path: string,
  options: CallOptions = {},
): Promise<T> {
  if (isFreshAuthRequired(options.method ?? "GET", path)) {
    return withFreshAuth(() => callOnce<T>(proxyBase, path, options), {
      instanceId: proxyInstanceId(proxyBase),
    });
  }
  return callOnce<T>(proxyBase, path, options);
}

async function callOnce<T>(proxyBase: string, path: string, options: CallOptions = {}): Promise<T> {
  const headers: Record<string, string> = {};
  if (options.body !== undefined) {
    headers["content-type"] = "application/json";
  }
  let res: Response;
  try {
    res = await consoleFetch(proxyUrl(proxyBase, path), {
      method: options.method ?? "GET",
      headers,
      body: options.body === undefined ? undefined : JSON.stringify(options.body),
      signal: options.signal ?? AbortSignal.timeout(options.timeoutMs ?? API_TIMEOUT_MS),
    });
  } catch (error) {
    if (options.signal?.aborted === true) {
      throw new RunnerError(0, "aborted", "Request cancelled.");
    }
    throw new RunnerError(
      0,
      "network_error",
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}`
        : "Cannot reach the runner.",
    );
  }
  if (!res.ok) {
    throw await readError(res);
  }
  // 204 and empty bodies (deletes, revokes) resolve to undefined.
  const text = res.status === 204 ? "" : await res.text();
  if (text.trim() === "") {
    return undefined as T;
  }
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new RunnerError(res.status, "bad_response", "Runner answered with invalid JSON.");
  }
}
// --- Invites (`instance:admin` only) ------------------------------------------
