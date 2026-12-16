// Proxy behavior: ownership and CSRF refusals, header stripping, upstream
// path mapping, single 401 refresh+retry for replayable bodies, no retry for
// streaming bodies, unbuffered SSE pass-through, and invalid_grant handling.

import { afterAll, beforeAll, beforeEach, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import { handleProxyRequest, MAX_REPLAYABLE_BODY_BYTES, type ProxyRuntime } from "./proxy.ts";
import { getInstance, insertConnectedInstance } from "./store.ts";
import { encryptToken, importVaultKey } from "./vault.ts";

const NOW = 1_800_000_000_000;

/** happy-dom strips the forbidden Origin header from constructed Requests;
 * wrap one with explicit headers (the browser transport sets Origin itself). */
function withHeaders(request: Request, extra: Record<string, string>): Request {
  const headers = new Headers(request.headers);
  for (const [name, value] of Object.entries(extra)) {
    headers.set(name, value);
  }
  return new Proxy(request, {
    get(target, property) {
      if (property === "headers") {
        return headers;
      }
      const value = Reflect.get(target, property, target) as unknown;
      return typeof value === "function"
        ? (value as (...args: unknown[]) => unknown).bind(target)
        : value;
    },
  });
}
const TOKEN_B64 = btoa(String.fromCharCode(...new Uint8Array(32).fill(17)));
const INSTANCE_ID = "inst-1";
const API_ORIGIN = "https://api.example.com";
const TOKEN_ENDPOINT = `${API_ORIGIN}/oauth/token`;
const CONSOLE_ORIGIN = "https://app.noite.now";

let t: TestEnv;
let db: D1Database;
let vaultKey: CryptoKey;

beforeAll(async () => {
  t = await createTestEnv();
  db = t.env["DB"] as D1Database;
  vaultKey = await importVaultKey(TOKEN_B64);
});

beforeEach(async () => {
  await t.reset();
});

afterAll(async () => {
  await t.dispose();
});

async function seed(
  options: {
    owner?: string;
    accessToken?: string;
    refreshToken?: string;
    accessExpiresAt?: number;
    scope?: string;
  } = {},
): Promise<void> {
  const accessToken = options.accessToken ?? "nt_old";
  const refreshToken = options.refreshToken ?? "rt_old";
  await insertConnectedInstance(db, {
    id: INSTANCE_ID,
    ownerUserId: options.owner ?? "user-1",
    kind: "connected",
    displayName: "Production",
    apiOrigin: API_ORIGIN,
    issuer: API_ORIGIN,
    authorizationEndpoint: `${API_ORIGIN}/oauth/authorize`,
    tokenEndpoint: TOKEN_ENDPOINT,
    revocationEndpoint: `${API_ORIGIN}/oauth/revoke`,
    clientId: CONSOLE_ORIGIN,
    scope: options.scope ?? "project:read",
    accessTokenEnc: await encryptToken(vaultKey, accessToken, INSTANCE_ID),
    accessExpiresAt: options.accessExpiresAt ?? NOW + 10 * 60_000,
    refreshTokenEnc: await encryptToken(vaultKey, refreshToken, INSTANCE_ID),
    now: NOW,
  });
}

function runtimeWith(fetchImpl: typeof fetch): ProxyRuntime {
  return { db, vaultKey, fetchImpl, now: () => NOW };
}

interface UpstreamCall {
  url: string;
  method: string;
  headers: Headers;
  bodyText: string | null;
}

function proxyRequest(path = "/projects?limit=1", init: RequestInit = {}): Request {
  return new Request(`${CONSOLE_ORIGIN}/api/i/${INSTANCE_ID}${path}`, init);
}

test("forwards to /api/v1, injects the bearer, strips cookies/hop-by-hop, and streams", async () => {
  await seed();
  const calls: UpstreamCall[] = [];
  const fetchImpl = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input instanceof Request ? input.url : input);
    const headers = new Headers(init?.headers);
    calls.push({
      bodyText: typeof init?.body === "string" ? init.body : null,
      headers,
      method: init?.method ?? "GET",
      url,
    });
    return new Response('{"projects":[]}', {
      status: 200,
      headers: {
        "content-type": "application/json",
        "x-trace": "kept",
        connection: "close",
        "set-cookie": "runner_cookie=leak",
      },
    });
  }) as typeof fetch;
  const request = proxyRequest("/projects?limit=1", {
    headers: {
      accept: "application/json",
      connection: "keep-alive",
      cookie: "better-auth.session_token=session-secret",
      "x-noite-console": "1",
    },
  });
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request,
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ projects: [] });
  expect(response.headers.get("x-trace")).toBe("kept");
  expect(response.headers.get("set-cookie")).toBeNull();
  expect(response.headers.get("connection")).toBeNull();
  expect(calls).toHaveLength(1);
  expect(calls[0]?.url).toBe("https://api.example.com/api/v1/projects?limit=1");
  expect(calls[0]?.headers.get("authorization")).toBe("Bearer nt_old");
  expect(calls[0]?.headers.get("cookie")).toBeNull();
  expect(calls[0]?.headers.get("connection")).toBeNull();
  expect(calls[0]?.headers.get("x-noite-console")).toBeNull();
});

test("a 401 triggers one refresh and one retry with the rotated access token", async () => {
  await seed();
  const upstream: UpstreamCall[] = [];
  let tokenCalls = 0;
  let tokenBody = "";
  const fetchImpl = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url === TOKEN_ENDPOINT) {
      tokenCalls += 1;
      tokenBody = typeof init?.body === "string" ? init.body : "";
      return Response.json({
        access_token: "nt_new",
        refresh_token: "rt_new",
        token_type: "Bearer",
        expires_in: 900,
        scope: "project:read project:deploy",
      });
    }
    const headers = new Headers(init?.headers);
    upstream.push({ bodyText: null, headers, method: init?.method ?? "GET", url });
    if (upstream.length === 1) {
      return new Response(JSON.stringify({ code: "expired", message: "token expired" }), {
        status: 401,
        headers: { "content-type": "application/json" },
      });
    }
    return Response.json({ projects: [{ id: "p1" }] });
  }) as typeof fetch;
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: proxyRequest("/projects"),
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ projects: [{ id: "p1" }] });
  expect(tokenCalls).toBe(1);
  expect(new URLSearchParams(tokenBody).get("grant_type")).toBe("refresh_token");
  expect(new URLSearchParams(tokenBody).get("refresh_token")).toBe("rt_old");
  expect(upstream).toHaveLength(2);
  expect(upstream[0]?.headers.get("authorization")).toBe("Bearer nt_old");
  expect(upstream[1]?.headers.get("authorization")).toBe("Bearer nt_new");
  const row = await getInstance(db, INSTANCE_ID);
  expect(row?.scope).toBe("project:read project:deploy");
});

test("a small buffered POST body is replayed after a 401", async () => {
  await seed();
  const bodies: string[] = [];
  const auths: string[] = [];
  let tokenCalls = 0;
  const fetchImpl = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url === TOKEN_ENDPOINT) {
      tokenCalls += 1;
      return Response.json({
        access_token: "nt_new",
        refresh_token: "rt_new",
        token_type: "Bearer",
        expires_in: 900,
      });
    }
    const headers = new Headers(init?.headers);
    auths.push(headers.get("authorization") ?? "");
    const body = init?.body;
    bodies.push(body instanceof Uint8Array ? new TextDecoder().decode(body) : String(body ?? ""));
    if (bodies.length === 1) {
      return new Response('{"code":"expired","message":"expired"}', { status: 401 });
    }
    return Response.json({ ok: true });
  }) as typeof fetch;
  const request = withHeaders(
    proxyRequest("/projects/p1/env", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name: "A", value: "v" }),
    }),
    { origin: CONSOLE_ORIGIN, "x-noite-console": "1" },
  );
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request,
    suffix: "projects/p1/env",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(response.status).toBe(200);
  expect(tokenCalls).toBe(1);
  expect(bodies).toEqual(['{"name":"A","value":"v"}', '{"name":"A","value":"v"}']);
  expect(auths).toEqual(["Bearer nt_old", "Bearer nt_new"]);
});

test("a streaming body is not replayed after a 401", async () => {
  await seed();
  let upstreamCalls = 0;
  let tokenCalls = 0;
  const fetchImpl = (async (input: string | URL | Request) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url === TOKEN_ENDPOINT) {
      tokenCalls += 1;
      return Response.json({ access_token: "nt_new", refresh_token: "rt_new" });
    }
    upstreamCalls += 1;
    return new Response(JSON.stringify({ code: "expired", message: "token expired" }), {
      status: 401,
      headers: { "content-type": "application/json" },
    });
  }) as typeof fetch;
  const large = new Uint8Array(MAX_REPLAYABLE_BODY_BYTES + 1);
  const request = withHeaders(
    new Request(`${CONSOLE_ORIGIN}/api/i/${INSTANCE_ID}/data/upload`, {
      method: "POST",
      headers: { "content-length": String(large.byteLength) },
      body: large,
    }),
    { origin: CONSOLE_ORIGIN, "x-noite-console": "1" },
  );
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request,
    suffix: "data/upload",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(response.status).toBe(401);
  expect(upstreamCalls).toBe(1);
  expect(tokenCalls).toBe(0);
});

test("SSE response bodies pass through unbuffered", async () => {
  await seed();
  const fetchImpl = (async (input: string | URL | Request) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url === TOKEN_ENDPOINT) {
      throw new Error("no refresh expected");
    }
    return new Response(
      new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(new TextEncoder().encode("data: hello\n\n"));
        },
      }),
      { status: 200, headers: { "content-type": "text/event-stream" } },
    );
  }) as typeof fetch;
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: proxyRequest("/events/stream", {
      headers: { accept: "text/event-stream" },
    }),
    suffix: "events/stream",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(response.status).toBe(200);
  expect(response.headers.get("content-type")).toBe("text/event-stream");
  const reader = response.body?.getReader();
  expect(reader).toBeDefined();
  if (!reader) {
    return;
  }
  const first = await reader.read();
  expect(new TextDecoder().decode(first.value)).toBe("data: hello\n\n");
  await reader.cancel();
});

test("ownership refusal never forwards and never touches tokens", async () => {
  await seed({ owner: "user-1" });
  let upstreamCalls = 0;
  let tokenCalls = 0;
  const fetchImpl = (async (input: string | URL | Request) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url === TOKEN_ENDPOINT) {
      tokenCalls += 1;
      throw new Error("should not refresh");
    }
    upstreamCalls += 1;
    return Response.json({});
  }) as typeof fetch;
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-2",
    instanceId: INSTANCE_ID,
    request: proxyRequest("/projects"),
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(response.status).toBe(403);
  expect(await response.json()).toMatchObject({ code: "instance_forbidden" });
  expect(upstreamCalls).toBe(0);
  expect(tokenCalls).toBe(0);

  const missing = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: "nope",
    request: proxyRequest("/projects"),
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(missing.status).toBe(404);
});

test("state-changing requests require matching Origin plus x-noite-console", async () => {
  await seed();
  let upstreamCalls = 0;
  const fetchImpl = (async (input: string | URL | Request) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url === TOKEN_ENDPOINT) {
      throw new Error("no refresh expected");
    }
    upstreamCalls += 1;
    return Response.json({ ok: true });
  }) as typeof fetch;
  const run = (headers: Record<string, string>) =>
    handleProxyRequest(runtimeWith(fetchImpl), {
      userId: "user-1",
      instanceId: INSTANCE_ID,
      request: withHeaders(
        proxyRequest("/projects/p1/deployments", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: "{}",
        }),
        headers,
      ),
      suffix: "projects/p1/deployments",
      consoleOrigin: CONSOLE_ORIGIN,
    });

  const noHeaders = await run({});
  expect(noHeaders.status).toBe(403);
  expect(await noHeaders.json()).toMatchObject({ code: "csrf_failed" });
  const wrongOrigin = await run({ origin: "https://evil.example", "x-noite-console": "1" });
  expect(wrongOrigin.status).toBe(403);
  const missingHeader = await run({ origin: CONSOLE_ORIGIN });
  expect(missingHeader.status).toBe(403);
  expect(upstreamCalls).toBe(0);

  const valid = await run({ origin: CONSOLE_ORIGIN, "x-noite-console": "1" });
  expect(valid.status).toBe(200);
  expect(upstreamCalls).toBe(1);
});

test("invalid_grant during refresh marks needs_reconnect and never retries the token", async () => {
  await seed({ accessExpiresAt: NOW - 1 });
  let tokenCalls = 0;
  let upstreamCalls = 0;
  const fetchImpl = (async (input: string | URL | Request) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url === TOKEN_ENDPOINT) {
      tokenCalls += 1;
      return new Response(JSON.stringify({ error: "invalid_grant" }), {
        status: 400,
        headers: { "content-type": "application/json" },
      });
    }
    upstreamCalls += 1;
    return Response.json({});
  }) as typeof fetch;
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: proxyRequest("/projects"),
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(response.status).toBe(409);
  expect(await response.json()).toMatchObject({ code: "needs_reconnect" });
  expect(tokenCalls).toBe(1);
  expect(upstreamCalls).toBe(0);
  const row = await getInstance(db, INSTANCE_ID);
  expect(row?.status).toBe("needs_reconnect");
  expect(row?.refresh_token_enc).toBeNull();
  expect(row?.access_token_enc).toBeNull();

  const second = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: proxyRequest("/projects"),
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(second.status).toBe(409);
  expect(await second.json()).toMatchObject({ code: "needs_reconnect" });
  expect(tokenCalls).toBe(1);
});

test("a 401 followed by invalid_grant fails closed without retrying upstream", async () => {
  await seed();
  let tokenCalls = 0;
  let upstreamCalls = 0;
  const fetchImpl = (async (input: string | URL | Request) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url === TOKEN_ENDPOINT) {
      tokenCalls += 1;
      return new Response(JSON.stringify({ error: "invalid_grant" }), {
        status: 400,
        headers: { "content-type": "application/json" },
      });
    }
    upstreamCalls += 1;
    return new Response('{"code":"expired","message":"expired"}', { status: 401 });
  }) as typeof fetch;
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: proxyRequest("/projects"),
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(response.status).toBe(409);
  expect(await response.json()).toMatchObject({ code: "needs_reconnect" });
  expect(tokenCalls).toBe(1);
  expect(upstreamCalls).toBe(1);
});

test("malformed traversal paths are refused before any upstream call", async () => {
  await seed();
  let upstreamCalls = 0;
  const fetchImpl = (async () => {
    upstreamCalls += 1;
    return Response.json({});
  }) as unknown as typeof fetch;
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: proxyRequest("/data/../secret"),
    suffix: "data/%2e%2e/secret",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(response.status).toBe(400);
  expect(await response.json()).toMatchObject({ code: "invalid_path" });
  expect(upstreamCalls).toBe(0);
});
