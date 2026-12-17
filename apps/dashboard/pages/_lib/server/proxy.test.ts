// Proxy behavior: ownership and CSRF refusals, header stripping, upstream
// path mapping, single 401 refresh+retry for replayable bodies, no retry for
// streaming bodies, unbuffered SSE pass-through, and invalid_grant handling.

import { afterAll, beforeAll, beforeEach, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import {
  endOnAbort,
  handleProxyRequest,
  MAX_REPLAYABLE_BODY_BYTES,
  type ProxyRuntime,
} from "./proxy.ts";
import { setConsoleSession, type ConsoleSessionInfo } from "./session.ts";
import { getInstance, insertConnectedInstance, insertConsoleUser } from "./store.ts";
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
  await insertConsoleUser(db, {
    id: "user-1",
    display_name: "Ada",
    email: "ada@example.com",
    created_at: NOW,
    last_seen_at: NOW,
  });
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
    principalId: "principal-1",
    kind: "connected",
    displayName: "Production",
    apiOrigin: API_ORIGIN,
    issuer: API_ORIGIN,
    authorizationEndpoint: `${API_ORIGIN}/oauth/authorize`,
    tokenEndpoint: TOKEN_ENDPOINT,
    revocationEndpoint: `${API_ORIGIN}/oauth/revoke`,
    clientId: CONSOLE_ORIGIN,
    scope: options.scope ?? "project:read",
    accessTokenEnc: await encryptToken(vaultKey, accessToken, INSTANCE_ID, "access"),
    accessExpiresAt: options.accessExpiresAt ?? NOW + 10 * 60_000,
    refreshTokenEnc: await encryptToken(vaultKey, refreshToken, INSTANCE_ID, "refresh"),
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
  const headers = new Headers(init.headers);
  const method = (init.method ?? "GET").toUpperCase();
  if (
    (method === "GET" || method === "HEAD") &&
    !headers.has("x-noite-console") &&
    !headers.has("sec-fetch-site")
  ) {
    // Every proxy method needs the console header or a same-origin fetch marker.
    headers.set("x-noite-console", "1");
  }
  return new Request(`${CONSOLE_ORIGIN}/api/i/${INSTANCE_ID}${path}`, { ...init, headers });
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
        "cache-control": "max-age=1",
        "x-request-id": "req-1",
        "x-trace": "dropped",
        "access-control-allow-origin": "*",
        "clear-site-data": '"cache"',
        connection: "close",
        "set-cookie": "runner_cookie=leak",
      },
    });
  }) as typeof fetch;
  const request = proxyRequest("/projects?limit=1", {
    headers: {
      accept: "application/json",
      connection: "keep-alive",
      cookie: "__Host-noite_console=session-secret",
      "idempotency-key": "idem-1",
      "x-forwarded-for": "203.0.113.5",
      "x-noite-console": "1",
      "x-runner-token": "secret",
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
  expect(response.headers.get("cache-control")).toBe("max-age=1");
  expect(response.headers.get("x-request-id")).toBe("req-1");
  expect(response.headers.get("content-security-policy")).toBe("sandbox; default-src 'none'");
  expect(response.headers.get("x-trace")).toBeNull();
  expect(response.headers.get("access-control-allow-origin")).toBeNull();
  expect(response.headers.get("clear-site-data")).toBeNull();
  expect(response.headers.get("set-cookie")).toBeNull();
  expect(response.headers.get("connection")).toBeNull();
  expect(calls).toHaveLength(1);
  expect(calls[0]?.url).toBe("https://api.example.com/api/v1/projects?limit=1");
  expect(calls[0]?.headers.get("authorization")).toBe("Bearer nt_old");
  expect(calls[0]?.headers.get("accept")).toBe("application/json");
  expect(calls[0]?.headers.get("idempotency-key")).toBe("idem-1");
  expect(calls[0]?.headers.get("cookie")).toBeNull();
  expect(calls[0]?.headers.get("connection")).toBeNull();
  expect(calls[0]?.headers.get("x-noite-console")).toBeNull();
  expect(calls[0]?.headers.get("x-forwarded-for")).toBeNull();
  expect(calls[0]?.headers.get("x-runner-token")).toBeNull();
});

test("a coded runner response reaches the browser decoded, with no stale length", async () => {
  await seed();
  const json = JSON.stringify({
    projects: Array.from({ length: 40 }, (_, i) => ({ id: `p${i}` })),
  });
  let upstreamEncoding: string | null = "unset";
  // The runtime's view of a gzip response it decoded: identity bytes, while
  // `content-encoding` and the compressed `content-length` stay (workerd/Cello).
  const fetchImpl = (async (_input: string | URL | Request, init?: RequestInit) => {
    upstreamEncoding = new Headers(init?.headers).get("accept-encoding");
    return new Response(json, {
      status: 200,
      headers: {
        "content-encoding": "gzip",
        "content-length": "309",
        "content-type": "application/json",
      },
    });
  }) as typeof fetch;
  const request = proxyRequest("/projects?limit=100", {
    headers: { "accept-encoding": "gzip, deflate, br, zstd", "x-noite-console": "1" },
  });
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request,
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(upstreamEncoding).toBeNull();
  expect(response.headers.get("content-encoding")).toBeNull();
  expect(response.headers.get("content-length")).toBeNull();
  expect(await response.text()).toBe(json);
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

test("proxy GET and all methods require the console header or same-origin fetch marker", async () => {
  await seed();
  let upstreamCalls = 0;
  const fetchImpl = (async () => {
    upstreamCalls += 1;
    return Response.json({ ok: true });
  }) as unknown as typeof fetch;
  const request = new Request(`${CONSOLE_ORIGIN}/api/i/${INSTANCE_ID}/projects`);
  const rejected = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request,
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(rejected.status).toBe(403);
  expect(await rejected.json()).toMatchObject({ code: "csrf_failed" });
  expect(upstreamCalls).toBe(0);

  const sameOrigin = withHeaders(new Request(`${CONSOLE_ORIGIN}/api/i/${INSTANCE_ID}/projects`), {
    "sec-fetch-site": "same-origin",
  });
  const accepted = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: sameOrigin,
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(accepted.status).toBe(200);
  expect(upstreamCalls).toBe(1);
});

test("destructive runner routes require fresh passkey auth", async () => {
  await seed();
  const gated: Array<{ method: string; suffix: string }> = [
    { method: "DELETE", suffix: "projects/p1" },
    { method: "DELETE", suffix: "members/m1" },
    { method: "POST", suffix: "projects/p1/tokens" },
    { method: "DELETE", suffix: "oidc-trust/t1" },
    { method: "POST", suffix: "invites" },
  ];
  const now = Date.now();
  const session = (freshAt: number, instanceId: string = INSTANCE_ID): ConsoleSessionInfo => ({
    user: { id: "user-1", email: "ada@example.com", name: "Ada" },
    session: {
      id: "s1",
      createdAt: new Date(now).toISOString(),
      expiresAt: new Date(now + 7 * 24 * 60 * 60_000).toISOString(),
      freshAuthAt: new Date(freshAt).toISOString(),
      freshAuthInstanceId: instanceId,
    },
  });
  for (const route of gated) {
    let upstreamCalls = 0;
    const fetchImpl = (async () => {
      upstreamCalls += 1;
      return Response.json({ ok: true });
    }) as unknown as typeof fetch;
    const request = withHeaders(
      proxyRequest(`/${route.suffix}`, {
        method: route.method,
        headers: { "content-type": "application/json" },
        body: route.method === "POST" ? "{}" : undefined,
      }),
      { origin: CONSOLE_ORIGIN, "x-noite-console": "1" },
    );
    const stale = await t.run(() => {
      setConsoleSession(session(now - 10 * 60_000));
      return handleProxyRequest(runtimeWith(fetchImpl), {
        userId: "user-1",
        instanceId: INSTANCE_ID,
        request,
        suffix: route.suffix,
        consoleOrigin: CONSOLE_ORIGIN,
      });
    });
    expect(stale.status).toBe(403);
    expect(await stale.json()).toMatchObject({ code: "fresh_auth_required" });
    expect(upstreamCalls).toBe(0);

    const wrongInstance = await t.run(() => {
      setConsoleSession(session(now, "other-instance"));
      return handleProxyRequest(runtimeWith(fetchImpl), {
        userId: "user-1",
        instanceId: INSTANCE_ID,
        request,
        suffix: route.suffix,
        consoleOrigin: CONSOLE_ORIGIN,
      });
    });
    expect(wrongInstance.status).toBe(403);
    expect(await wrongInstance.json()).toMatchObject({ code: "fresh_auth_required" });
    expect(upstreamCalls).toBe(0);

    const fresh = await t.run(() => {
      setConsoleSession(session(now));
      return handleProxyRequest(runtimeWith(fetchImpl), {
        userId: "user-1",
        instanceId: INSTANCE_ID,
        request,
        suffix: route.suffix,
        consoleOrigin: CONSOLE_ORIGIN,
      });
    });
    expect(fresh.status).toBe(200);
    expect(upstreamCalls).toBe(1);
  }
});

test("a fetch failure returns a fixed message without leaking host or port details", async () => {
  await seed();
  const fetchImpl = (async () => {
    throw new Error("connect ECONNREFUSED 10.0.0.5:9999");
  }) as unknown as typeof fetch;
  const response = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: proxyRequest("/projects"),
    suffix: "projects",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(response.status).toBe(502);
  const body = (await response.json()) as { code: string; message: string };
  expect(body.code).toBe("runner_unreachable");
  expect(body.message).toBe("Cannot reach the instance.");
  expect(body.message).not.toContain("ECONNREFUSED");
  expect(body.message).not.toContain("10.0.0.5");
  const row = await getInstance(db, INSTANCE_ID);
  expect(row?.status).toBe("unreachable");
  expect(row?.status_message).toBe("Instance request failed.");
});

test("encoded slash and double-encoded segments are refused before any upstream call", async () => {
  await seed();
  let upstreamCalls = 0;
  const fetchImpl = (async () => {
    upstreamCalls += 1;
    return Response.json({});
  }) as unknown as typeof fetch;
  for (const suffix of [
    "projects/a%2F..%2F..%2Foauth",
    "projects/%252e%252e/secret",
    "projects/a%5C..%5Csecret",
  ]) {
    const response = await handleProxyRequest(runtimeWith(fetchImpl), {
      userId: "user-1",
      instanceId: INSTANCE_ID,
      request: proxyRequest(`/${suffix}`),
      suffix,
      consoleOrigin: CONSOLE_ORIGIN,
    });
    expect(response.status).toBe(400);
    expect(await response.json()).toMatchObject({ code: "invalid_path" });
  }
  expect(upstreamCalls).toBe(0);
});

test("an upstream stream that aborts mid-flight ends the proxied body instead of erroring", async () => {
  const encoder = new TextEncoder();
  let sent = false;
  const upstream = new ReadableStream<Uint8Array>({
    pull(controller) {
      if (!sent) {
        sent = true;
        controller.enqueue(encoder.encode("data: one\n\n"));
        return;
      }
      controller.error(new TypeError("terminated"));
    },
  });
  const text = await new Response(endOnAbort(upstream)).text();
  expect(text).toBe("data: one\n\n");
});

test("allowlisted Void email routes map to the instance API root with the same sanitizing", async () => {
  await seed();
  const calls: UpstreamCall[] = [];
  const fetchImpl = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input instanceof Request ? input.url : input);
    const headers = new Headers(init?.headers);
    const body = init?.body;
    calls.push({
      bodyText:
        body === null || body === undefined
          ? null
          : typeof body === "string"
            ? body
            : body instanceof Uint8Array
              ? new TextDecoder().decode(body)
              : null,
      headers,
      method: init?.method ?? "GET",
      url,
    });
    return new Response('{"sharedDomain":"mail.example.com"}', {
      status: 200,
      headers: {
        "content-type": "application/json",
        "set-cookie": "runner_cookie=leak",
        "x-request-id": "req-9",
      },
    });
  }) as typeof fetch;
  const getRequest = proxyRequest("/void/projects/app_1/email/settings?view=1", {
    headers: {
      accept: "application/json",
      cookie: "__Host-noite_console=session-secret",
      "x-noite-console": "1",
    },
  });
  const getResponse = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: getRequest,
    suffix: "void/projects/app_1/email/settings",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(getResponse.status).toBe(200);
  expect(getResponse.headers.get("set-cookie")).toBeNull();
  expect(getResponse.headers.get("x-request-id")).toBe("req-9");
  expect(calls[0]?.url).toBe("https://api.example.com/projects/app_1/email/settings?view=1");
  expect(calls[0]?.headers.get("authorization")).toBe("Bearer nt_old");
  expect(calls[0]?.headers.get("cookie")).toBeNull();
  expect(calls[0]?.headers.get("x-noite-console")).toBeNull();

  const postRequest = withHeaders(
    proxyRequest("/void/projects/app_1/email/destinations", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-noite-console": "1",
      },
      body: JSON.stringify({ address: "user@example.com" }),
    }),
    { origin: CONSOLE_ORIGIN },
  );
  const postResponse = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: postRequest,
    suffix: "void/projects/app_1/email/destinations",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(postResponse.status).toBe(200);
  expect(calls[1]?.method).toBe("POST");
  expect(calls[1]?.url).toBe("https://api.example.com/projects/app_1/email/destinations");
  expect(calls[1]?.headers.get("authorization")).toBe("Bearer nt_old");
  expect(calls[1]?.bodyText).toBe(JSON.stringify({ address: "user@example.com" }));
});

test("the Void proxy allowlist refuses non-email paths and unsupported methods", async () => {
  await seed();
  let upstreamCalls = 0;
  const fetchImpl = (async () => {
    upstreamCalls += 1;
    return Response.json({});
  }) as unknown as typeof fetch;
  for (const suffix of [
    "void",
    "void/projects",
    "void/projects/app_1",
    "void/projects/app_1/email",
    "void/projects/app_1/env",
    "void/projects//email/settings",
    "void/groups",
  ]) {
    const response = await handleProxyRequest(runtimeWith(fetchImpl), {
      userId: "user-1",
      instanceId: INSTANCE_ID,
      request: proxyRequest(`/${suffix}`),
      suffix,
      consoleOrigin: CONSOLE_ORIGIN,
    });
    expect(response.status).toBe(404);
    expect(await response.json()).toMatchObject({ code: "not_found" });
  }
  const patch = new Request(
    `${CONSOLE_ORIGIN}/api/i/${INSTANCE_ID}/void/projects/app_1/email/settings`,
    {
      method: "PATCH",
      headers: {
        "content-type": "application/json",
        "x-noite-console": "1",
        origin: CONSOLE_ORIGIN,
      },
      body: "{}",
    },
  );
  const patchResponse = await handleProxyRequest(runtimeWith(fetchImpl), {
    userId: "user-1",
    instanceId: INSTANCE_ID,
    request: withHeaders(patch, { origin: CONSOLE_ORIGIN }),
    suffix: "void/projects/app_1/email/settings",
    consoleOrigin: CONSOLE_ORIGIN,
  });
  expect(patchResponse.status).toBe(405);
  expect(await patchResponse.json()).toMatchObject({ code: "method_not_allowed" });
  expect(upstreamCalls).toBe(0);
});
