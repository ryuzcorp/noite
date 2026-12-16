// Instance proxy: `/api/i/<instanceId>/*` -> `<api origin>/api/v1/*`.
// Requires a console session and instance ownership; enforces CSRF on
// state-changing methods; strips cookies and hop-by-hop headers; injects the
// vaulted bearer; refreshes once on 401 when the body is replayable; streams
// request and response bodies (SSE must pass through unbuffered).

import { assertSameOriginCsrf, isStateChangingMethod } from "./csrf.ts";
import { ConsoleError, errorResponse } from "./errors.ts";
import { fetchNoRedirect } from "./http.ts";
import { ensureAccessToken } from "./refresh.ts";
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

const REQUEST_STRIP_HEADERS: Record<string, true> = {
  authorization: true,
  connection: true,
  "content-length": true,
  cookie: true,
  host: true,
  "keep-alive": true,
  origin: true,
  "proxy-authenticate": true,
  "proxy-authorization": true,
  referer: true,
  te: true,
  trailer: true,
  "transfer-encoding": true,
  upgrade: true,
  "x-noite-console": true,
};

const RESPONSE_STRIP_HEADERS: Record<string, true> = {
  connection: true,
  "keep-alive": true,
  "proxy-authenticate": true,
  "proxy-authorization": true,
  "set-cookie": true,
  te: true,
  trailer: true,
  "transfer-encoding": true,
  upgrade: true,
};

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
    if (decoded === "." || decoded === ".." || decoded.includes("\\")) {
      throw new ConsoleError(400, "invalid_path", "Invalid request path.");
    }
  }
  return raw;
}

function targetUrl(instance: InstanceRow, suffix: string, requestUrl: URL): string {
  const target = new URL(instance.api_origin);
  const clean = normalizeSuffix(suffix);
  target.pathname = clean === "" ? "/api/v1" : `/api/v1/${clean}`;
  target.search = requestUrl.search;
  return target.toString();
}

function upstreamHeaders(request: Request, accessToken: string): Headers {
  const headers = new Headers();
  for (const [name, value] of request.headers) {
    if (REQUEST_STRIP_HEADERS[name.toLowerCase()] === true) {
      continue;
    }
    headers.append(name, value);
  }
  headers.set("authorization", `Bearer ${accessToken}`);
  return headers;
}

function responseFromUpstream(upstream: Response): Response {
  const headers = new Headers();
  for (const [name, value] of upstream.headers) {
    if (RESPONSE_STRIP_HEADERS[name.toLowerCase()] === true) {
      continue;
    }
    headers.append(name, value);
  }
  const body =
    upstream.status === 204 || upstream.status === 205 || upstream.status === 304
      ? null
      : upstream.body;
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
    if (isStateChangingMethod(request.method)) {
      assertSameOriginCsrf(request, input.consoleOrigin);
    }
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
    const requestUrl = new URL(request.url);
    const url = targetUrl(instance, input.suffix, requestUrl);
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
    } catch (error) {
      await touchInstanceUsed(runtime.db, instance.id, now()).catch(() => {});
      await runtime.db
        .prepare(
          "UPDATE instance SET status = 'unreachable', status_message = ?, updated_at = ? WHERE id = ? AND status = 'ok'",
        )
        .bind(
          error instanceof Error ? error.message : "Instance request failed.",
          now(),
          instance.id,
        )
        .run()
        .catch(() => {});
      throw new ConsoleError(
        502,
        "runner_unreachable",
        error instanceof Error
          ? `Cannot reach the instance: ${error.message}`
          : "Cannot reach the instance.",
      );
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
