// Instance proxy: `/api/i/<instanceId>/*` -> `<api origin>/api/v1/*`.
// The allowlisted Void platform email routes
// (`/api/i/<instanceId>/void/projects/<id>/email/*`) map to the instance API
// root (`<api origin>/projects/<id>/email/*`). Requires a console session and
// instance ownership; enforces CSRF on state-changing methods; strips cookies
// and hop-by-hop headers; injects the vaulted bearer; refreshes once on 401
// when the body is replayable; streams request and response bodies (SSE must
// pass through unbuffered).

import { isFreshAuthRequired } from "../destructive-routes.ts";
import { assertConsoleRequestHeader, assertSameOriginCsrf, isStateChangingMethod } from "./csrf.ts";
import { ConsoleError, errorResponse } from "./errors.ts";
import { fetchNoRedirect } from "./http.ts";
import { ensureAccessToken } from "./refresh.ts";
import { requireFreshAuth } from "./session.ts";
import { getInstance, touchInstanceUsed, type InstanceRow } from "./store.ts";

export const MAX_REPLAYABLE_BODY_BYTES = 1_048_576;

export interface ProxyRuntime {
  db: D1Database;
  vaultKey: CryptoKey;
  fetchImpl?: typeof fetch;
  now?: () => number;
}

export interface ProxyInput {
  userId: string;
  instanceId: string;
  request: Request;
  /** Path below `/api/i/<instanceId>/` (no leading slash, percent-encoded). */
  suffix: string;
  /** Expected console origin for CSRF checks; defaults to the request origin. */
  consoleOrigin?: string;
}

/** Request headers forwarded to the runner. Everything else (cookies,
 * authorization, origin, forwarded-*, x-noite-console, etc.) is dropped.
 * `accept-encoding` stays with the runtime: a Worker that names it gets the
 * coded body raw, and the response below never carries `content-encoding`. */
const REQUEST_HEADER_ALLOWLIST: Record<string, true> = {
  accept: true,
  "content-type": true,
  "content-length": true,
  "if-none-match": true,
  "if-match": true,
  "idempotency-key": true,
  "last-event-id": true,
  range: true,
  "user-agent": true,
};

/** Response headers forwarded from the runner, plus the SSE streaming
 * header. Set-Cookie, CORS, Clear-Site-Data, etc. never pass through. */
const RESPONSE_HEADER_ALLOWLIST: Record<string, true> = {
  "cache-control": true,
  "content-disposition": true,
  "content-length": true,
  "content-type": true,
  etag: true,
  "last-modified": true,
  "retry-after": true,
  "x-accel-buffering": true,
  "x-noite-truncated": true,
  "x-request-id": true,
};

const PROXY_CSP = "sandbox; default-src 'none'";

/** Methods the allowlisted Void platform email proxy accepts. */
const VOID_EMAIL_METHODS: Record<string, true> = {
  GET: true,
  POST: true,
  PUT: true,
  DELETE: true,
};

interface ProxyTarget {
  /** Absolute path on the instance origin (no query string). */
  path: string;
  /** True when the route maps to the instance API root, not `/api/v1`. */
  voidRoute: boolean;
}

export function resolveProxyTarget(clean: string): ProxyTarget {
  const segments = clean === "" ? [] : clean.split("/");
  if (segments[0] === "void") {
    const valid =
      segments.length >= 5 &&
      segments[1] === "projects" &&
      segments[2] !== undefined &&
      segments[2] !== "" &&
      segments[3] === "email" &&
      segments[4] !== undefined &&
      segments[4] !== "" &&
      segments.every((segment) => segment !== "");
    if (!valid) {
      throw new ConsoleError(404, "not_found", "Unknown instance route.");
    }
    return {
      path: `/projects/${segments[2]}/email/${segments.slice(4).join("/")}`,
      voidRoute: true,
    };
  }
  return {
    path: clean === "" ? "/api/v1" : `/api/v1/${clean}`,
    voidRoute: false,
  };
}

interface BodyPlan {
  replayable: boolean;
  body: Uint8Array | ReadableStream<Uint8Array> | null;
  contentLength: number | null;
}

function concatChunks(chunks: readonly Uint8Array[], total: number): Uint8Array {
  const combined = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    combined.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return combined;
}

/** Buffer small bodies for 401 replay; keep large/unknown streams streaming. */
async function planRequestBody(request: Request): Promise<BodyPlan> {
  const method = request.method.toUpperCase();
  if (method === "GET" || method === "HEAD") {
    return { replayable: true, body: null, contentLength: null };
  }
  if (request.body === null) {
    return { replayable: true, body: null, contentLength: 0 };
  }
  const lengthHeader = request.headers.get("content-length");
  const declaredLength =
    lengthHeader !== null && /^\d+$/u.test(lengthHeader.trim())
      ? Number(lengthHeader.trim())
      : null;
  if (declaredLength !== null && declaredLength > MAX_REPLAYABLE_BODY_BYTES) {
    return { replayable: false, body: request.body, contentLength: declaredLength };
  }
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) {
      break;
    }
    if (value !== undefined && value.byteLength > 0) {
      chunks.push(value);
      total += value.byteLength;
      if (total > MAX_REPLAYABLE_BODY_BYTES) {
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            for (const chunk of chunks) {
              controller.enqueue(chunk);
            }
          },
          async pull(controller) {
            const next = await reader.read();
            if (next.done) {
              controller.close();
            } else if (next.value !== undefined) {
              controller.enqueue(next.value);
            }
          },
          cancel(reason) {
            return reader.cancel(reason);
          },
        });
        return { replayable: false, body: stream, contentLength: declaredLength };
      }
    }
  }
  return { replayable: true, body: concatChunks(chunks, total), contentLength: total };
}

function normalizeSuffix(suffix: string): string {
  const raw = suffix.replace(/^\/+/u, "");
  if (raw === "") {
    return "";
  }
  for (const segment of raw.split("/")) {
    let decoded: string;
    try {
      decoded = decodeURIComponent(segment);
    } catch {
      throw new ConsoleError(400, "invalid_path", "Invalid request path.");
    }
    if (
      decoded === "." ||
      decoded === ".." ||
      decoded.includes("/") ||
      decoded.includes("\\") ||
      decoded.includes("%")
    ) {
      throw new ConsoleError(400, "invalid_path", "Invalid request path.");
    }
  }
  return raw;
}

function targetUrl(instance: InstanceRow, target: ProxyTarget, requestUrl: URL): string {
  const url = new URL(instance.api_origin);
  url.pathname = target.path;
  url.search = requestUrl.search;
  return url.toString();
}

function upstreamHeaders(request: Request, accessToken: string): Headers {
  const headers = new Headers();
  for (const [name, value] of request.headers) {
    if (REQUEST_HEADER_ALLOWLIST[name.toLowerCase()] !== true) {
      continue;
    }
    headers.append(name, value);
  }
  headers.set("authorization", `Bearer ${accessToken}`);
  return headers;
}

/** Re-stream an upstream body, ending it (not erroring) when the upstream
 * aborts: the browser left (request.signal aborted the upstream fetch) or
 * the runner dropped the connection. An errored body would surface as an
 * unhandled "terminated" failure in the console server; clients already
 * treat a closed stream as "reconnect". */
export function endOnAbort(body: ReadableStream<Uint8Array>): ReadableStream<Uint8Array> {
  const reader = body.getReader();
  return new ReadableStream<Uint8Array>({
    async pull(controller) {
      try {
        const { done, value } = await reader.read();
        if (done) {
          controller.close();
        } else {
          controller.enqueue(value);
        }
      } catch {
        controller.close();
      }
    },
    cancel(reason) {
      return reader.cancel(reason).catch(() => {});
    },
  });
}

function responseFromUpstream(upstream: Response): Response {
  // The runtime decodes a coded body but keeps the coded `content-length`
  // (as workerd does), so that length does not describe the bytes we stream.
  const decoded = upstream.headers.has("content-encoding");
  const headers = new Headers();
  for (const [name, value] of upstream.headers) {
    const lower = name.toLowerCase();
    if (RESPONSE_HEADER_ALLOWLIST[lower] !== true || (decoded && lower === "content-length")) {
      continue;
    }
    headers.append(name, value);
  }
  headers.set("content-security-policy", PROXY_CSP);
  const body =
    upstream.status === 204 ||
    upstream.status === 205 ||
    upstream.status === 304 ||
    upstream.body === null
      ? null
      : endOnAbort(upstream.body);
  return new Response(body, {
    status: upstream.status,
    statusText: upstream.statusText,
    headers,
  });
}

export async function handleProxyRequest(
  runtime: ProxyRuntime,
  input: ProxyInput,
): Promise<Response> {
  try {
    const request = input.request;
    assertConsoleRequestHeader(request);
    if (isStateChangingMethod(request.method)) {
      assertSameOriginCsrf(request, input.consoleOrigin);
    }
    const suffix = normalizeSuffix(input.suffix);
    const instance = await getInstance(runtime.db, input.instanceId);
    if (instance === null) {
      throw new ConsoleError(404, "instance_not_found", "Instance not found.");
    }
    if (instance.owner_user_id !== input.userId) {
      throw new ConsoleError(
        403,
        "instance_forbidden",
        "This instance belongs to another account.",
      );
    }
    if (isFreshAuthRequired(request.method, suffix)) {
      requireFreshAuth(instance.id);
    }
    const target = resolveProxyTarget(suffix);
    if (target.voidRoute && VOID_EMAIL_METHODS[request.method.toUpperCase()] !== true) {
      throw new ConsoleError(405, "method_not_allowed", "Method not allowed on this route.");
    }
    const requestUrl = new URL(request.url);
    const url = targetUrl(instance, target, requestUrl);
    const plan = await planRequestBody(request);
    const fetchImpl = runtime.fetchImpl ?? fetch;
    const now = runtime.now ?? Date.now;
    const upstreamSignal = request.signal;

    let token = (await ensureAccessToken(runtime, instance.id)).accessToken;
    const send = async (bearer: string): Promise<Response> => {
      const headers = upstreamHeaders(request, bearer);
      if (plan.contentLength !== null && !(plan.body === null && plan.contentLength === 0)) {
        headers.set("content-length", String(plan.contentLength));
      }
      const init: RequestInit & { duplex?: "half" } = {
        method: request.method,
        headers,
        body: plan.body === null ? undefined : (plan.body as BodyInit),
        credentials: "omit",
        cache: "no-store",
        signal: upstreamSignal,
      };
      if (!plan.replayable) {
        init.duplex = "half";
      }
      return fetchNoRedirect(fetchImpl, url, init);
    };

    let upstream: Response;
    try {
      upstream = await send(token);
    } catch {
      await touchInstanceUsed(runtime.db, instance.id, now()).catch(() => {});
      await runtime.db
        .prepare(
          "UPDATE instance SET status = 'unreachable', status_message = ?, updated_at = ? WHERE id = ? AND status = 'ok'",
        )
        .bind("Instance request failed.", now(), instance.id)
        .run()
        .catch(() => {});
      throw new ConsoleError(502, "runner_unreachable", "Cannot reach the instance.");
    }

    if (upstream.status === 401 && plan.replayable) {
      await upstream.body?.cancel().catch(() => {});
      try {
        const refreshed = await ensureAccessToken(runtime, instance.id, {
          staleAccessToken: token,
        });
        token = refreshed.accessToken;
        upstream = await send(token);
      } catch (error) {
        if (error instanceof ConsoleError) {
          throw error;
        }
        throw new ConsoleError(502, "refresh_failed", "Could not refresh the instance token.");
      }
    }

    await touchInstanceUsed(runtime.db, instance.id, now()).catch(() => {});
    return responseFromUpstream(upstream);
  } catch (error) {
    return errorResponse(error);
  }
}
