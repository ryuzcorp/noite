// Connect-flow validation: origin rules, SSRF fencing, discovery issuer and
// endpoint origin pins, callback state/nonce/owner/expiry checks, the
// browser-binding cookie, offline-access requirement, and token encryption.

import { afterAll, beforeAll, beforeEach, describe, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import { PATCH as patchInstanceSignin } from "../../routes/api/instances/[id].ts";
import { SCOPES } from "../_identity/scopes.ts";
import {
  clearOAuthNonceCookie,
  completeConnect,
  defaultDisplayNameForOrigin,
  disconnectInstance,
  fetchRunnerMe,
  oauthNonceCookieName,
  parseDiscovery,
  parseRunnerMe,
  PENDING_TTL_MS,
  sanitizeReturnTo,
  serializeOAuthNonceCookie,
  setInstanceSignin,
  startConnect,
  startReconnect,
  startSignin,
  startStepup,
  validateCallbackQuery,
} from "./connect.ts";
import { ConsoleError, isConsoleError } from "./errors.ts";
import { assertPublicInstanceTarget, normalizeInstanceOrigin } from "./origins.ts";
import {
  getInstance,
  getPending,
  insertConnectedInstance,
  insertUserAndInstance,
  listInstances,
  type InstanceRow,
} from "./store.ts";
import {
  createConsoleSession,
  hashSessionToken,
  setConsoleSession,
  type ConsoleSessionInfo,
} from "./session.ts";
import { decryptToken, encryptToken, importVaultKey, s256CodeChallenge } from "./vault.ts";

const NOW = 1_800_000_000_000;
const TOKEN_B64 = btoa(String.fromCharCode(...new Uint8Array(32).fill(5)));
const API_ORIGIN = "https://api.example.com";
const CONSOLE_ORIGIN = "https://app.noite.now";
const DISCOVERY = {
  issuer: API_ORIGIN,
  authorization_endpoint: `${API_ORIGIN}/oauth/authorize`,
  token_endpoint: `${API_ORIGIN}/oauth/token`,
  revocation_endpoint: `${API_ORIGIN}/oauth/revoke`,
};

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

async function seedConsoleUser(id: string, name = "Ada", email: string | null = "ada@example.com") {
  await db
    .prepare(
      `INSERT OR IGNORE INTO console_user (id, display_name, email, created_at, last_seen_at)
       VALUES (?, ?, ?, ?, ?)`,
    )
    .bind(id, name, email, NOW, NOW)
    .run();
}

async function seedUserAndSession(
  userId: string,
  options: {
    freshAuthAt?: number;
    createdAt?: number;
    freshAuthInstanceId?: string | null;
  } = {},
): Promise<{ sessionId: string; token: string }> {
  await seedConsoleUser(userId);
  const created = await createConsoleSession(db, userId, options.createdAt ?? NOW, {
    freshAuthAt: options.freshAuthAt ?? NOW,
    freshAuthInstanceId: options.freshAuthInstanceId ?? null,
  });
  return { sessionId: created.info.session.id, token: created.token };
}

async function seedInstanceFor(
  ownerUserId: string,
  overrides: Partial<InstanceRow> = {},
): Promise<InstanceRow> {
  const id = overrides.id ?? "inst-seed";
  const principalId = overrides.principal_id ?? "principal-1";
  const apiOrigin = overrides.api_origin ?? API_ORIGIN;
  await insertConnectedInstance(db, {
    id,
    ownerUserId,
    principalId,
    signinEnabled: overrides.signin_enabled === 1,
    kind: "connected",
    displayName: "Production",
    apiOrigin,
    issuer: apiOrigin,
    authorizationEndpoint: `${apiOrigin}/oauth/authorize`,
    tokenEndpoint: `${apiOrigin}/oauth/token`,
    revocationEndpoint: `${apiOrigin}/oauth/revoke`,
    clientId: CONSOLE_ORIGIN,
    scope: "project:read",
    accessTokenEnc: await encryptToken(vaultKey, "nt_old", id, "access"),
    accessExpiresAt: NOW + 900_000,
    refreshTokenEnc: await encryptToken(vaultKey, "rt_old", id, "refresh"),
    now: NOW,
  });
  return (await getInstance(db, id)) as InstanceRow;
}

afterAll(async () => {
  await t.dispose();
});

const DEFAULT_ME = {
  principal: { id: "principal-1", name: "Ada", admin: true },
  identity: { sub: "id-user-1", email: "ada@example.com", name: "Ada" },
  scopes: ["instance:admin"],
};

function fakeFetch(
  options: {
    token?: Record<string, unknown> | Response;
    discovery?: unknown;
    me?: unknown | Response;
    onToken?: (body: URLSearchParams, init?: RequestInit) => void;
    onMe?: (init?: RequestInit) => void;
    calls?: string[];
  } = {},
): typeof fetch {
  return (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input instanceof Request ? input.url : input);
    options.calls?.push(url);
    if (url.endsWith("/.well-known/oauth-authorization-server")) {
      if (options.discovery instanceof Response) {
        return options.discovery.clone();
      }
      if (typeof options.discovery === "function") {
        return (options.discovery as (url: string) => Response | Promise<Response>)(url);
      }
      if (options.discovery === undefined) {
        const origin = new URL(url).origin;
        return Response.json({
          ...DISCOVERY,
          issuer: origin,
          authorization_endpoint: `${origin}/oauth/authorize`,
          token_endpoint: `${origin}/oauth/token`,
          revocation_endpoint: `${origin}/oauth/revoke`,
        });
      }
      return Response.json(options.discovery);
    }
    if (url.endsWith("/oauth/token")) {
      const raw = typeof init?.body === "string" ? init.body : "";
      options.onToken?.(new URLSearchParams(raw), init);
      if (options.token instanceof Response) {
        return options.token.clone();
      }
      return Response.json(
        options.token ?? {
          access_token: "nt_access_token",
          refresh_token: "rt_refresh_token",
          token_type: "Bearer",
          expires_in: 900,
          scope: "project:read project:deploy",
          auth_time: Math.floor(NOW / 1000),
        },
      );
    }
    if (url.endsWith("/api/v1/me")) {
      options.onMe?.(init);
      if (options.me instanceof Response) {
        return options.me.clone();
      }
      return Response.json(options.me ?? DEFAULT_ME);
    }
    if (url.endsWith("/oauth/revoke")) {
      return Response.json({ revoked: true });
    }
    throw new Error(`Unexpected fetch ${url}`);
  }) as typeof fetch;
}

const publicResolver = async (): Promise<string[]> => ["93.184.216.34"];

async function startedFlow(
  options: { consoleOrigin?: string; userId?: string; fetchImpl?: typeof fetch } = {},
) {
  const userId = options.userId ?? "user-1";
  await seedConsoleUser(userId);
  return startConnect(
    {
      db,
      allowLoopback: false,
      now: () => NOW,
      fetchImpl: options.fetchImpl ?? fakeFetch(),
      resolveHost: publicResolver,
    },
    {
      userId,
      consoleOrigin: options.consoleOrigin ?? CONSOLE_ORIGIN,
      rawUrl: API_ORIGIN,
      displayName: "Production",
    },
  );
}

async function instanceCount(): Promise<number> {
  const row = await db.prepare("SELECT COUNT(*) AS count FROM instance").first<{ count: number }>();
  return Number(row?.count ?? 0);
}

/** Simulate a concurrent insert winning the origin/principal lookup race by
 * hiding the first lookup and returning the real row afterwards. */
function racingInstanceLookup(inner: D1Database): D1Database {
  let skippedFirst = false;
  return new Proxy(inner, {
    get(target, property) {
      if (property === "prepare") {
        return (query: string) => {
          const statement = target.prepare(query);
          if (!query.includes("FROM instance WHERE api_origin = ? AND principal_id = ?")) {
            return statement;
          }
          return new Proxy(statement, {
            get(stmtTarget, stmtProperty) {
              if (stmtProperty === "bind") {
                return (...args: unknown[]) => {
                  const bound = statement.bind(...args);
                  return new Proxy(bound, {
                    get(boundTarget, boundProperty) {
                      if (boundProperty === "first") {
                        return async () => {
                          if (!skippedFirst) {
                            skippedFirst = true;
                            return null;
                          }
                          return boundTarget.first();
                        };
                      }
                      const value = Reflect.get(boundTarget, boundProperty, boundTarget);
                      return typeof value === "function" ? value.bind(boundTarget) : value;
                    },
                  });
                };
              }
              const value = Reflect.get(stmtTarget, stmtProperty, stmtTarget);
              return typeof value === "function" ? value.bind(stmtTarget) : value;
            },
          });
        };
      }
      const value = Reflect.get(target, property, target);
      return typeof value === "function" ? value.bind(target) : value;
    },
  }) as D1Database;
}

describe("instance origin validation", () => {
  test("normalizes https origins and rejects credentials, paths, queries, and plain http", () => {
    expect(normalizeInstanceOrigin("https://api.example.com/", { allowLoopback: false })).toBe(
      API_ORIGIN,
    );
    for (const raw of [
      "https://user:pass@api.example.com",
      "https://api.example.com/path",
      "https://api.example.com?x=1",
      "https://api.example.com#frag",
      "http://api.example.com",
      "not a url",
    ]) {
      expect(() => normalizeInstanceOrigin(raw, { allowLoopback: true })).toThrow(ConsoleError);
    }
  });

  test("loopback is allowed only in development", () => {
    expect(normalizeInstanceOrigin("http://localhost:9080", { allowLoopback: true })).toBe(
      "http://localhost:9080",
    );
    expect(() =>
      normalizeInstanceOrigin("http://localhost:9080", { allowLoopback: false }),
    ).toThrow(ConsoleError);
    expect(() =>
      normalizeInstanceOrigin("https://127.0.0.1:9080", { allowLoopback: false }),
    ).toThrow(ConsoleError);
  });

  test("SSRF guard refuses private, loopback, link-local, and IPv6 local resolved targets", async () => {
    for (const address of [
      "127.0.0.1",
      "10.1.2.3",
      "172.16.0.1",
      "192.168.1.1",
      "169.254.169.254",
      "100.64.0.1",
      "0.0.0.0",
      "224.0.0.1",
      "::1",
      "fc00::1",
      "fd12:3456::1",
      "fe80::1",
      "::ffff:127.0.0.1",
      "2001:db8::1",
    ]) {
      await expect(
        assertPublicInstanceTarget(API_ORIGIN, async () => [address]),
      ).rejects.toBeInstanceOf(ConsoleError);
    }
    await expect(
      assertPublicInstanceTarget(API_ORIGIN, async () => ["93.184.216.34"]),
    ).resolves.toBeUndefined();
    await expect(
      assertPublicInstanceTarget("https://127.0.0.1", publicResolver),
    ).rejects.toBeInstanceOf(ConsoleError);
  });

  test("startConnect refuses a private resolved target before any discovery fetch", async () => {
    const calls: string[] = [];
    await expect(
      startConnect(
        {
          db,
          allowLoopback: false,
          now: () => NOW,
          fetchImpl: fakeFetch({ calls }),
          resolveHost: async () => ["10.0.0.7"],
        },
        {
          userId: "user-1",
          consoleOrigin: CONSOLE_ORIGIN,
          rawUrl: API_ORIGIN,
        },
      ),
    ).rejects.toMatchObject({ code: "private_target" });
    expect(calls).toEqual([]);
  });
});

describe("discovery validation", () => {
  test("requires issuer and every endpoint to share the instance origin", () => {
    expect(parseDiscovery(API_ORIGIN, DISCOVERY)).toEqual({
      issuer: API_ORIGIN,
      authorizationEndpoint: DISCOVERY.authorization_endpoint,
      tokenEndpoint: DISCOVERY.token_endpoint,
      revocationEndpoint: DISCOVERY.revocation_endpoint,
    });
    expect(() =>
      parseDiscovery(API_ORIGIN, { ...DISCOVERY, issuer: "https://evil.example" }),
    ).toThrow(expect.objectContaining({ code: "issuer_mismatch" }));
    expect(() =>
      parseDiscovery(API_ORIGIN, {
        ...DISCOVERY,
        token_endpoint: "https://evil.example/oauth/token",
      }),
    ).toThrow(expect.objectContaining({ code: "endpoint_origin_mismatch" }));
    expect(() =>
      parseDiscovery(API_ORIGIN, { ...DISCOVERY, revocation_endpoint: undefined }),
    ).toThrow(expect.objectContaining({ code: "discovery_invalid" }));
  });

  test("startConnect rejects a malicious discovery without writing a pending row", async () => {
    await expect(
      startConnect(
        {
          db,
          allowLoopback: false,
          now: () => NOW,
          fetchImpl: fakeFetch({ discovery: { ...DISCOVERY, issuer: "https://evil.example" } }),
          resolveHost: publicResolver,
        },
        { userId: "user-1", consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
      ),
    ).rejects.toMatchObject({ code: "issuer_mismatch" });
    const rows = await db.prepare("SELECT COUNT(*) AS count FROM oauth_pending").first<{
      count: number;
    }>();
    expect(Number(rows?.count ?? 0)).toBe(0);
  });

  test("refuses discovery redirects without following them", async () => {
    let calls = 0;
    const redirectFetch = (async () => {
      calls += 1;
      return new Response(null, {
        status: 302,
        headers: { location: "https://evil.example/discovery" },
      });
    }) as unknown as typeof fetch;
    await expect(
      startConnect(
        {
          db,
          allowLoopback: false,
          now: () => NOW,
          fetchImpl: redirectFetch,
          resolveHost: publicResolver,
        },
        { userId: "user-1", consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
      ),
    ).rejects.toMatchObject({ code: "discovery_unreachable" });
    expect(calls).toBe(1);
  });
});

describe("pending connect flow", () => {
  test("stores PKCE state server-side and returns the authorize URL with the contract params", async () => {
    const started = await startedFlow();
    const url = new URL(started.authorizeUrl);
    expect(url.origin + url.pathname).toBe(`${API_ORIGIN}/oauth/authorize`);
    const params = url.searchParams;
    expect(params.get("response_type")).toBe("code");
    expect(params.get("client_id")).toBe(CONSOLE_ORIGIN);
    expect(params.get("redirect_uri")).toBe(`${CONSOLE_ORIGIN}/oauth/callback`);
    expect(params.get("resource")).toBe("noite:instance");
    expect(params.get("state")).toBe(started.state);
    expect(params.get("code_challenge_method")).toBe("S256");
    expect(params.get("code_challenge")).toMatch(/^[A-Za-z0-9_-]{43}$/u);
    const scopeNames = (params.get("scope") ?? "").split(" ");
    for (const option of SCOPES) {
      expect(scopeNames).toContain(option.scope);
    }
    expect(scopeNames).toContain("offline_access");

    const pending = await getPending(db, started.state);
    expect(pending).not.toBeNull();
    if (pending === null) {
      return;
    }
    expect(pending.owner_user_id).toBe("user-1");
    expect(pending.nonce).toBe(started.nonce);
    expect(pending.code_verifier).not.toBe("");
    expect(await s256CodeChallenge(pending.code_verifier)).toBe(params.get("code_challenge"));
    expect(pending.expires_at).toBe(NOW + PENDING_TTL_MS);
    expect(pending.instance_id).toBeNull();

    const cookie = serializeOAuthNonceCookie(CONSOLE_ORIGIN, started.nonce);
    expect(oauthNonceCookieName(CONSOLE_ORIGIN)).toBe("__Host-noite_oauth_nonce");
    expect(cookie).toContain(`__Host-noite_oauth_nonce=${started.nonce}`);
    expect(cookie).toContain("Path=/;");
    expect(cookie).toContain("HttpOnly");
    expect(cookie).toContain("SameSite=Lax");
    expect(cookie).toContain("Secure");
    expect(cookie).toContain(`Max-Age=${PENDING_TTL_MS / 1000}`);
    expect(cookie).not.toContain("Domain=");
    const devCookie = serializeOAuthNonceCookie("http://127.0.0.1:5199", "dev-nonce");
    expect(oauthNonceCookieName("http://127.0.0.1:5199")).toBe("noite_oauth_nonce");
    expect(devCookie).toContain("noite_oauth_nonce=dev-nonce");
    expect(devCookie).not.toContain("__Host-");
    expect(devCookie).toContain("Path=/oauth/callback");
    expect(devCookie).not.toContain("Secure");
    expect(clearOAuthNonceCookie(CONSOLE_ORIGIN)).toContain("__Host-noite_oauth_nonce=;");
  });

  test("exchange stores encrypted tokens, narrows scope from the token response, and finishes", async () => {
    const started = await startedFlow();
    const tokenBodies: URLSearchParams[] = [];
    const tokenInits: RequestInit[] = [];
    const result = await completeConnect(
      {
        db,
        vaultKey,
        allowLoopback: false,
        now: () => NOW + 5000,
        fetchImpl: fakeFetch({
          onToken: (body, init) => {
            tokenBodies.push(body);
            if (init !== undefined) {
              tokenInits.push(init);
            }
          },
        }),
        resolveHost: publicResolver,
      },
      {
        userId: "user-1",
        consoleOrigin: CONSOLE_ORIGIN,
        query: new URLSearchParams({
          code: "code-123",
          state: started.state,
          iss: API_ORIGIN,
        }),
        nonceCookie: started.nonce,
      },
    );
    expect(result.reconnected).toBe(false);
    const tokenBody = tokenBodies[0];
    expect(tokenBody?.get("grant_type")).toBe("authorization_code");
    expect(tokenBody?.get("code")).toBe("code-123");
    expect(tokenBody?.get("redirect_uri")).toBe(`${CONSOLE_ORIGIN}/oauth/callback`);
    expect(tokenBody?.get("client_id")).toBe(CONSOLE_ORIGIN);
    expect(tokenBody?.get("resource")).toBe("noite:instance");
    expect(tokenBody?.get("code_verifier")).toMatch(/^[A-Za-z0-9_-]{43,128}$/u);
    expect(new Headers(tokenInits[0]?.headers).get("content-type")).toContain(
      "application/x-www-form-urlencoded",
    );

    const row = await getInstance(db, result.instanceId);
    expect(row).not.toBeNull();
    if (row === null) {
      return;
    }
    expect(row.status).toBe("ok");
    expect(row.owner_user_id).toBe("user-1");
    expect(row.signin_enabled).toBe(0);
    expect(row.scope).toBe("project:read project:deploy");
    expect(row.access_token_enc).not.toContain("nt_access_token");
    expect(row.refresh_token_enc).not.toContain("rt_refresh_token");
    if (row.access_token_enc !== null) {
      expect(await decryptToken(vaultKey, row.access_token_enc, row.id, "access")).toBe(
        "nt_access_token",
      );
    }
    if (row.refresh_token_enc !== null) {
      expect(await decryptToken(vaultKey, row.refresh_token_enc, row.id, "refresh")).toBe(
        "rt_refresh_token",
      );
    }
    expect(await getPending(db, started.state)).toBeNull();
  });

  test("rejects a callback from another console user and stores nothing", async () => {
    const started = await startedFlow({ userId: "user-1" });
    await expect(
      completeConnect(
        { db, vaultKey, allowLoopback: false, now: () => NOW + 1000, fetchImpl: fakeFetch() },
        {
          userId: "user-2",
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "code-123", state: started.state }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "forbidden" });
    expect(await instanceCount()).toBe(0);
  });

  test("binds the callback to the browser nonce cookie and refuses a missing or wrong cookie", async () => {
    for (const nonceCookie of [null, "wrong-nonce"]) {
      const started = await startedFlow();
      await expect(
        completeConnect(
          { db, vaultKey, allowLoopback: false, now: () => NOW + 1000, fetchImpl: fakeFetch() },
          {
            userId: "user-1",
            consoleOrigin: CONSOLE_ORIGIN,
            query: new URLSearchParams({ code: "code-123", state: started.state }),
            nonceCookie,
          },
        ),
      ).rejects.toMatchObject({ code: "state_binding_mismatch" });
      expect(await instanceCount()).toBe(0);
    }
  });

  test("state mismatch, issuer mismatch, and expired pending rows refuse and store nothing", async () => {
    const started = await startedFlow();
    await expect(
      completeConnect(
        { db, vaultKey, allowLoopback: false, now: () => NOW + 1000, fetchImpl: fakeFetch() },
        {
          userId: "user-1",
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "code-123", state: "not-the-state" }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "state_mismatch" });

    await expect(
      completeConnect(
        { db, vaultKey, allowLoopback: false, now: () => NOW + 1000, fetchImpl: fakeFetch() },
        {
          userId: "user-1",
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({
            code: "code-123",
            state: started.state,
            iss: "https://evil.example",
          }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "iss_mismatch" });
    expect(await instanceCount()).toBe(0);

    const second = await startedFlow();
    const pending = await getPending(db, second.state);
    expect(pending).not.toBeNull();
    await expect(
      completeConnect(
        {
          db,
          vaultKey,
          allowLoopback: false,
          now: () => NOW + PENDING_TTL_MS + 1,
          fetchImpl: fakeFetch(),
        },
        {
          userId: "user-1",
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "code-123", state: second.state }),
          nonceCookie: second.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "expired_state" });
    expect(await instanceCount()).toBe(0);
  });

  test("validateCallbackQuery reports the exact refusal reasons", () => {
    const pending = {
      state: "s1",
      owner_user_id: "u1",
      mode: "connect" as const,
      return_to: null,
      instance_id: null,
      api_origin: API_ORIGIN,
      issuer: API_ORIGIN,
      authorization_endpoint: DISCOVERY.authorization_endpoint,
      token_endpoint: DISCOVERY.token_endpoint,
      revocation_endpoint: DISCOVERY.revocation_endpoint,
      display_name: "Prod",
      kind: "connected" as const,
      nonce: "n1",
      code_verifier: "v",
      redirect_uri: `${CONSOLE_ORIGIN}/oauth/callback`,
      client_id: CONSOLE_ORIGIN,
      scope: "project:read",
      created_at: NOW,
      expires_at: NOW + 1000,
    };
    const capture = (fn: () => void): string => {
      try {
        fn();
        return "";
      } catch (error) {
        return isConsoleError(error) ? error.code : "non-console";
      }
    };
    expect(
      capture(() =>
        validateCallbackQuery({
          pending: null,
          query: new URLSearchParams({ state: "s1", code: "c" }),
          userId: "u1",
          nonceCookie: "n1",
          nowMs: NOW,
        }),
      ),
    ).toBe("state_mismatch");
    expect(
      capture(() =>
        validateCallbackQuery({
          pending,
          query: new URLSearchParams({ state: "s1", iss: API_ORIGIN }),
          userId: "u1",
          nonceCookie: "n1",
          nowMs: NOW,
        }),
      ),
    ).toBe("missing_code");
  });

  test("missing refresh_token fails with offline-access guidance and stores nothing", async () => {
    const started = await startedFlow();
    const error = await completeConnect(
      {
        db,
        vaultKey,
        allowLoopback: false,
        now: () => NOW + 1000,
        fetchImpl: fakeFetch({
          token: { access_token: "nt_only_access", token_type: "Bearer", expires_in: 900 },
        }),
        resolveHost: publicResolver,
      },
      {
        userId: "user-1",
        consoleOrigin: CONSOLE_ORIGIN,
        query: new URLSearchParams({
          code: "code-123",
          state: started.state,
          iss: API_ORIGIN,
        }),
        nonceCookie: started.nonce,
      },
    ).catch((caught: unknown) => caught);
    expect(error).toBeInstanceOf(ConsoleError);
    if (error instanceof ConsoleError) {
      expect(error.code).toBe("offline_access_required");
      expect(error.status).toBe(400);
      expect(error.message).toBe("Allow offline access so the console stays connected.");
    }
    expect(await instanceCount()).toBe(0);
    expect(await getPending(db, started.state)).toBeNull();
  });
  test("rejects a callback without iss even when state and nonce match", async () => {
    const started = await startedFlow();
    await expect(
      completeConnect(
        { db, vaultKey, allowLoopback: false, now: () => NOW + 1000, fetchImpl: fakeFetch() },
        {
          userId: "user-1",
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "code-123", state: started.state }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "iss_mismatch" });
    expect(await instanceCount()).toBe(0);
    expect(await getPending(db, started.state)).toBeNull();
  });

  test("authorize URL appends parameters onto an endpoint that already has a query", async () => {
    const calls: string[] = [];
    await seedConsoleUser("user-1");
    const started = await startConnect(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch({
          calls,
          discovery: {
            ...DISCOVERY,
            authorization_endpoint: `${API_ORIGIN}/oauth/authorize?tenant=acme`,
          },
        }),
        resolveHost: publicResolver,
      },
      { userId: "user-1", consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    const url = new URL(started.authorizeUrl);
    expect(url.origin + url.pathname).toBe(`${API_ORIGIN}/oauth/authorize`);
    expect(url.searchParams.get("tenant")).toBe("acme");
    expect(url.searchParams.get("state")).toBe(started.state);
    expect(url.searchParams.get("response_type")).toBe("code");
    expect(started.authorizeUrl.match(/\?/gu)?.length).toBe(1);
  });

  test("caps discovery and token JSON bodies at 64 KiB", async () => {
    const huge = "x".repeat(64 * 1024 + 1);
    const discoveryFetch = (async (input: string | URL | Request) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith("/.well-known/oauth-authorization-server")) {
        return new Response(JSON.stringify({ ...DISCOVERY, padding: huge }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      throw new Error(`Unexpected fetch ${url}`);
    }) as typeof fetch;
    await expect(
      startConnect(
        {
          db,
          allowLoopback: false,
          now: () => NOW,
          fetchImpl: discoveryFetch,
          resolveHost: publicResolver,
        },
        { userId: "user-1", consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
      ),
    ).rejects.toMatchObject({ code: "discovery_invalid" });

    const started = await startedFlow();
    const hugeTokenFetch = (async (input: string | URL | Request) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith("/oauth/token")) {
        return new Response(
          JSON.stringify({
            access_token: "nt_access",
            refresh_token: "rt_refresh",
            padding: huge,
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      throw new Error(`Unexpected fetch ${url}`);
    }) as typeof fetch;
    await expect(
      completeConnect(
        {
          db,
          vaultKey,
          allowLoopback: false,
          now: () => NOW + 1000,
          fetchImpl: hugeTokenFetch,
          resolveHost: publicResolver,
        },
        {
          userId: "user-1",
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({
            code: "code-123",
            state: started.state,
            iss: API_ORIGIN,
          }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "token_exchange_invalid" });
    expect(await instanceCount()).toBe(0);
  });

  test("returns fixed messages for unreachable fetch errors without leaking details", async () => {
    const secret = "connect ECONNREFUSED 10.0.0.5:9999";
    await expect(
      startConnect(
        {
          db,
          allowLoopback: false,
          now: () => NOW,
          fetchImpl: (async () => {
            throw new Error(secret);
          }) as unknown as typeof fetch,
          resolveHost: publicResolver,
        },
        { userId: "user-1", consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
      ),
    ).rejects.toMatchObject({
      code: "discovery_unreachable",
      message: "Cannot reach the instance.",
    });
  });

  test("re-runs the public-target check before the token exchange", async () => {
    await seedConsoleUser("user-1");
    const started = await startConnect(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      { userId: "user-1", consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    const tokenCalls: string[] = [];
    await expect(
      completeConnect(
        {
          db,
          vaultKey,
          allowLoopback: false,
          now: () => NOW + 1000,
          fetchImpl: fakeFetch({ calls: tokenCalls }),
          resolveHost: async () => ["10.0.0.8"],
        },
        {
          userId: "user-1",
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({
            code: "code-123",
            state: started.state,
            iss: API_ORIGIN,
          }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "private_target" });
    expect(tokenCalls).toEqual([]);
    expect(await instanceCount()).toBe(0);
  });
});

describe("instance sign-in flows", () => {
  test("insertUserAndInstance rolls back the user when the instance hits a UNIQUE conflict", async () => {
    await seedConsoleUser("owner-1");
    await seedInstanceFor("owner-1", { id: "inst-existing", principal_id: "principal-1" });
    await expect(
      insertUserAndInstance(
        db,
        {
          id: "orphan-user",
          display_name: "Orphan",
          email: null,
          created_at: NOW,
          last_seen_at: NOW,
        },
        {
          id: "inst-new",
          ownerUserId: "orphan-user",
          principalId: "principal-1",
          signinEnabled: true,
          kind: "connected",
          displayName: "Production",
          apiOrigin: API_ORIGIN,
          issuer: API_ORIGIN,
          authorizationEndpoint: `${API_ORIGIN}/oauth/authorize`,
          tokenEndpoint: `${API_ORIGIN}/oauth/token`,
          revocationEndpoint: `${API_ORIGIN}/oauth/revoke`,
          clientId: CONSOLE_ORIGIN,
          scope: "project:read",
          accessTokenEnc: "a",
          accessExpiresAt: NOW,
          refreshTokenEnc: "r",
          now: NOW,
        },
      ),
    ).rejects.toThrow();
    expect(await getInstance(db, "inst-new")).toBeNull();
    const orphan = await db
      .prepare("SELECT COUNT(*) AS count FROM console_user WHERE id = ?")
      .bind("orphan-user")
      .first<{ count: number }>();
    expect(Number(orphan?.count)).toBe(0);
  });

  test("sign-in recovers from a UNIQUE race by signing in as the existing owner", async () => {
    await seedConsoleUser("owner-1", "Owner");
    await seedInstanceFor("owner-1", {
      id: "inst-raced",
      principal_id: "principal-1",
      signin_enabled: 1,
    });
    const started = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    const result = await completeConnect(
      {
        db: racingInstanceLookup(db),
        vaultKey,
        allowLoopback: false,
        now: () => NOW + 5000,
        fetchImpl: fakeFetch({
          token: {
            access_token: "nt_raced_access",
            refresh_token: "rt_raced_refresh",
            token_type: "Bearer",
            expires_in: 900,
            auth_time: Math.floor(NOW / 1000),
          },
        }),
        resolveHost: publicResolver,
      },
      {
        userId: null,
        consoleOrigin: CONSOLE_ORIGIN,
        query: new URLSearchParams({ code: "code-1", state: started.state, iss: API_ORIGIN }),
        nonceCookie: started.nonce,
      },
    );
    expect(result.mode).toBe("signin");
    expect(result.userId).toBe("owner-1");
    expect(result.instanceId).toBe("inst-raced");
    expect(result.reconnected).toBe(true);
    const users = await db
      .prepare("SELECT COUNT(*) AS count FROM console_user")
      .first<{ count: number }>();
    expect(Number(users?.count)).toBe(1);
    const rows = await listInstances(db, "owner-1");
    expect(rows).toHaveLength(1);
    expect(rows[0]?.signin_enabled).toBe(1);
    const row = await getInstance(db, "inst-raced");
    if (row?.access_token_enc !== null && row?.access_token_enc !== undefined) {
      expect(await decryptToken(vaultKey, row.access_token_enc, row.id, "access")).toBe(
        "nt_raced_access",
      );
    }
    if (row?.refresh_token_enc !== null && row?.refresh_token_enc !== undefined) {
      expect(await decryptToken(vaultKey, row.refresh_token_enc, row.id, "refresh")).toBe(
        "rt_raced_refresh",
      );
    }
  });

  test("sign-in creates a console user, connects the instance and starts a fresh session", async () => {
    const calls: string[] = [];
    const started = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch({ calls }),
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN, returnTo: "/i/inst-1?tab=logs" },
    );
    const pending = await getPending(db, started.state);
    expect(pending?.mode).toBe("signin");
    expect(pending?.owner_user_id).toBeNull();
    expect(pending?.return_to).toBe("/i/inst-1?tab=logs");
    expect(calls).toEqual([`${API_ORIGIN}/.well-known/oauth-authorization-server`]);

    let meAuth: string | null = null;
    const result = await completeConnect(
      {
        db,
        vaultKey,
        allowLoopback: false,
        now: () => NOW + 5000,
        fetchImpl: fakeFetch({
          calls,
          token: {
            access_token: "nt_access_token",
            refresh_token: "rt_refresh_token",
            token_type: "Bearer",
            expires_in: 900,
            scope: "project:read project:deploy",
            auth_time: Math.floor((NOW - 60_000) / 1000),
          },
          onMe: (init) => {
            meAuth = new Headers(init?.headers).get("authorization");
          },
        }),
        resolveHost: publicResolver,
      },
      {
        userId: null,
        consoleOrigin: CONSOLE_ORIGIN,
        query: new URLSearchParams({
          code: "code-123",
          state: started.state,
          iss: API_ORIGIN,
        }),
        nonceCookie: started.nonce,
      },
    );
    expect(result.mode).toBe("signin");
    expect(result.returnTo).toBe("/i/inst-1?tab=logs");
    expect(result.session).not.toBeNull();
    if (result.session === null) return;
    expect(meAuth).toBe("Bearer nt_access_token");
    expect(calls).toContain(`${API_ORIGIN}/api/v1/me`);
    const user = await db
      .prepare("SELECT * FROM console_user WHERE id = ?")
      .bind(result.userId)
      .first<{ display_name: string; email: string | null }>();
    expect(user).toMatchObject({ display_name: "Ada", email: "ada@example.com" });
    const instance = await getInstance(db, result.instanceId);
    expect(instance?.owner_user_id).toBe(result.userId);
    expect(instance?.principal_id).toBe("principal-1");
    expect(instance?.signin_enabled).toBe(1);
    expect(instance?.display_name).toBe("example.com");
    expect(defaultDisplayNameForOrigin("https://api.noite.now")).toBe("noite.now");
    expect(defaultDisplayNameForOrigin("https://API.Example.COM")).toBe("example.com");
    expect(defaultDisplayNameForOrigin("https://noite.now")).toBe("noite.now");
    expect(await getPending(db, started.state)).toBeNull();
    const session = await db
      .prepare("SELECT * FROM console_session WHERE user_id = ?")
      .bind(result.userId)
      .first<{
        fresh_auth_at: number;
        fresh_auth_instance_id: string | null;
        token_hash: string;
      }>();
    expect(session?.fresh_auth_at).toBe(NOW - 60_000);
    expect(session?.fresh_auth_instance_id).toBe(result.instanceId);
    expect(session?.token_hash).not.toBe(result.session.token);
    expect(session?.token_hash).toBe(await hashSessionToken(result.session.token));
  });

  test("sign-in clamps a future auth_time to the callback time", async () => {
    const started = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    const callbackNow = NOW + 5000;
    const result = await completeConnect(
      {
        db,
        vaultKey,
        allowLoopback: false,
        now: () => callbackNow,
        fetchImpl: fakeFetch({
          token: {
            access_token: "nt_access_token",
            refresh_token: "rt_refresh_token",
            token_type: "Bearer",
            expires_in: 900,
            scope: "project:read project:deploy",
            auth_time: Math.floor((NOW + 24 * 60 * 60_000) / 1000),
          },
        }),
        resolveHost: publicResolver,
      },
      {
        userId: null,
        consoleOrigin: CONSOLE_ORIGIN,
        query: new URLSearchParams({ code: "code-1", state: started.state, iss: API_ORIGIN }),
        nonceCookie: started.nonce,
      },
    );
    const session = await db
      .prepare(
        "SELECT fresh_auth_at, fresh_auth_instance_id FROM console_session WHERE user_id = ?",
      )
      .bind(result.userId)
      .first<{ fresh_auth_at: number; fresh_auth_instance_id: string | null }>();
    expect(session).toEqual({
      fresh_auth_at: callbackNow,
      fresh_auth_instance_id: result.instanceId,
    });
  });

  test("sign-in refuses rows whose instance cannot sign in", async () => {
    await seedConsoleUser("user-1");
    await seedInstanceFor("user-1", { id: "inst-connected", signin_enabled: 0 });
    const started = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    await expect(
      completeConnect(
        {
          db,
          vaultKey,
          allowLoopback: false,
          now: () => NOW + 5000,
          fetchImpl: fakeFetch(),
          resolveHost: publicResolver,
        },
        {
          userId: null,
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "code-1", state: started.state, iss: API_ORIGIN }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({
      code: "signin_not_enabled",
      message:
        "This instance is connected to a console account but is not allowed to sign in. Sign in with your sign-in instance and enable it on the Account page.",
    });
    expect(await getPending(db, started.state)).toBeNull();
    const sessions = await db
      .prepare("SELECT COUNT(*) AS count FROM console_session")
      .first<{ count: number }>();
    expect(Number(sessions?.count)).toBe(0);
  });

  test("sign-in with an incoming cookie session deletes that session before issuing a new one", async () => {
    const old = await seedUserAndSession("user-old", {
      freshAuthInstanceId: "inst-old",
    });
    const started = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    const result = await completeConnect(
      {
        db,
        vaultKey,
        allowLoopback: false,
        now: () => NOW + 5000,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      {
        userId: "user-old",
        sessionId: old.sessionId,
        consoleOrigin: CONSOLE_ORIGIN,
        query: new URLSearchParams({ code: "code-1", state: started.state, iss: API_ORIGIN }),
        nonceCookie: started.nonce,
      },
    );
    expect(result.session).not.toBeNull();
    const oldRow = await db
      .prepare("SELECT COUNT(*) AS count FROM console_session WHERE id = ?")
      .bind(old.sessionId)
      .first<{ count: number }>();
    expect(Number(oldRow?.count)).toBe(0);
    const rows = await db
      .prepare("SELECT id FROM console_session WHERE user_id = ?")
      .bind(result.userId)
      .all<{ id: string }>();
    expect(rows.results ?? []).toHaveLength(1);
    expect(rows.results?.[0]?.id).toBe(result.session?.info.session.id);
  });

  test("sign-in refuses a token response without auth_time", async () => {
    const started = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    await expect(
      completeConnect(
        {
          db,
          vaultKey,
          allowLoopback: false,
          now: () => NOW + 5000,
          fetchImpl: fakeFetch({
            token: {
              access_token: "nt_access_token",
              refresh_token: "rt_refresh_token",
              token_type: "Bearer",
              expires_in: 900,
            },
          }),
          resolveHost: publicResolver,
        },
        {
          userId: null,
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "code-1", state: started.state, iss: API_ORIGIN }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "token_exchange_invalid" });
    expect(await getPending(db, started.state)).toBeNull();
    const counts = await db
      .prepare(
        `SELECT
           (SELECT COUNT(*) FROM console_user) AS users,
           (SELECT COUNT(*) FROM console_session) AS sessions,
           (SELECT COUNT(*) FROM instance) AS instances`,
      )
      .first<{ users: number; sessions: number; instances: number }>();
    expect(counts).toEqual({ users: 0, sessions: 0, instances: 0 });
  });

  test("sign-in for an existing principal reuses its owner and rotates the tokens", async () => {
    const fetchImpl = fakeFetch();
    const firstStart = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl,
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    const first = await completeConnect(
      {
        db,
        vaultKey,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl,
        resolveHost: publicResolver,
      },
      {
        userId: null,
        consoleOrigin: CONSOLE_ORIGIN,
        query: new URLSearchParams({ code: "c1", state: firstStart.state, iss: API_ORIGIN }),
        nonceCookie: firstStart.nonce,
      },
    );
    expect(first.session).not.toBeNull();
    const secondStart = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW + 60_000,
        fetchImpl: fakeFetch({
          token: {
            access_token: "nt_new_access",
            refresh_token: "rt_new_refresh",
            token_type: "Bearer",
            expires_in: 900,
            scope: "project:read project:deploy",
            auth_time: Math.floor((NOW + 60_000) / 1000),
          },
        }),
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    const second = await completeConnect(
      {
        db,
        vaultKey,
        allowLoopback: false,
        now: () => NOW + 60_000,
        fetchImpl: fakeFetch({
          token: {
            access_token: "nt_new_access",
            refresh_token: "rt_new_refresh",
            token_type: "Bearer",
            expires_in: 900,
            scope: "project:read project:deploy",
            auth_time: Math.floor((NOW + 60_000) / 1000),
          },
        }),
        resolveHost: publicResolver,
      },
      {
        userId: null,
        consoleOrigin: CONSOLE_ORIGIN,
        query: new URLSearchParams({ code: "c2", state: secondStart.state, iss: API_ORIGIN }),
        nonceCookie: secondStart.nonce,
      },
    );
    expect(second.userId).toBe(first.userId);
    expect(second.instanceId).toBe(first.instanceId);
    expect(second.reconnected).toBe(true);
    expect(second.session?.token).not.toBe(first.session?.token);
    const count = await db
      .prepare("SELECT COUNT(*) AS count FROM console_user")
      .first<{ count: number }>();
    expect(Number(count?.count)).toBe(1);
    const row = await getInstance(db, first.instanceId);
    expect(row?.scope).toBe("project:read project:deploy");
    expect(row?.signin_enabled).toBe(1);
    if (row?.access_token_enc !== null && row?.access_token_enc !== undefined) {
      expect(await decryptToken(vaultKey, row.access_token_enc, row.id, "access")).toBe(
        "nt_new_access",
      );
    }
  });

  test("connect refuses an instance principal already claimed by another console user", async () => {
    await seedConsoleUser("user-a", "Ada");
    await seedConsoleUser("user-b", "Bob", "bob@example.com");
    await seedInstanceFor("user-a");
    const started = await startConnect(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      { userId: "user-b", consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    await expect(
      completeConnect(
        {
          db,
          vaultKey,
          allowLoopback: false,
          now: () => NOW + 1000,
          fetchImpl: fakeFetch(),
          resolveHost: publicResolver,
        },
        {
          userId: "user-b",
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "code-1", state: started.state, iss: API_ORIGIN }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "instance_claimed" });
    const rows = await db
      .prepare("SELECT * FROM instance WHERE owner_user_id = ?")
      .bind("user-b")
      .all();
    expect(rows.results ?? []).toHaveLength(0);
    expect(await getPending(db, started.state)).toBeNull();
  });

  test("reconnect refuses a different returned principal", async () => {
    await seedConsoleUser("user-1");
    await seedInstanceFor("user-1", { id: "inst-rec", principal_id: "principal-1" });
    const started = await startReconnect(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      { userId: "user-1", consoleOrigin: CONSOLE_ORIGIN, instanceId: "inst-rec" },
    );
    await expect(
      completeConnect(
        {
          db,
          vaultKey,
          allowLoopback: false,
          now: () => NOW + 1000,
          fetchImpl: fakeFetch({
            me: {
              principal: { id: "principal-2", name: "Eve", admin: false },
              identity: { sub: "id-user-2", email: "eve@example.com", name: "Eve" },
              scopes: [],
            },
          }),
          resolveHost: publicResolver,
        },
        {
          userId: "user-1",
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "code-1", state: started.state, iss: API_ORIGIN }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "principal_mismatch" });
    const row = await getInstance(db, "inst-rec");
    expect(row?.principal_id).toBe("principal-1");
    if (row?.refresh_token_enc !== null && row?.refresh_token_enc !== undefined) {
      expect(await decryptToken(vaultKey, row.refresh_token_enc, row.id, "refresh")).toBe("rt_old");
    }
  });

  test("step-up authorizes with prompt=login&max_age=0 and sets fresh_auth_at", async () => {
    const seeded = await seedUserAndSession("user-1", { freshAuthAt: NOW });
    await seedInstanceFor("user-1", { id: "inst-step", principal_id: "principal-1" });
    const started = await startStepup(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      {
        userId: "user-1",
        consoleOrigin: CONSOLE_ORIGIN,
        instanceId: "inst-step",
        returnTo: "/i/inst-step/p/p1?tab=env",
      },
    );
    const authorize = new URL(started.authorizeUrl);
    expect(authorize.searchParams.get("prompt")).toBe("login");
    expect(authorize.searchParams.get("max_age")).toBe("0");
    const pending = await getPending(db, started.state);
    expect(pending?.mode).toBe("stepup");
    expect(pending?.return_to).toBe("/i/inst-step/p/p1?tab=env");

    const stepNow = NOW + 5 * 60_000;
    const result = await completeConnect(
      {
        db,
        vaultKey,
        allowLoopback: false,
        now: () => stepNow,
        fetchImpl: fakeFetch({
          token: {
            access_token: "nt_step_access",
            refresh_token: "rt_step_refresh",
            token_type: "Bearer",
            expires_in: 900,
            auth_time: Math.floor(NOW / 1000),
          },
        }),
        resolveHost: publicResolver,
      },
      {
        userId: "user-1",
        sessionId: seeded.sessionId,
        consoleOrigin: CONSOLE_ORIGIN,
        query: new URLSearchParams({ code: "code-step", state: started.state, iss: API_ORIGIN }),
        nonceCookie: started.nonce,
      },
    );
    expect(result.mode).toBe("stepup");
    expect(result.returnTo).toBe("/i/inst-step/p/p1?tab=env");
    const session = await db
      .prepare("SELECT fresh_auth_at, fresh_auth_instance_id FROM console_session WHERE id = ?")
      .bind(seeded.sessionId)
      .first<{ fresh_auth_at: number; fresh_auth_instance_id: string | null }>();
    expect(session?.fresh_auth_at).toBe(stepNow);
    expect(session?.fresh_auth_instance_id).toBe("inst-step");
    const row = await getInstance(db, "inst-step");
    if (row?.access_token_enc !== null && row?.access_token_enc !== undefined) {
      expect(await decryptToken(vaultKey, row.access_token_enc, row.id, "access")).toBe(
        "nt_step_access",
      );
    }
  });

  test("step-up refuses stale or missing auth_time with stale_auth", async () => {
    const seeded = await seedUserAndSession("user-1", {
      freshAuthAt: NOW,
      freshAuthInstanceId: "inst-other",
    });
    await seedInstanceFor("user-1", { id: "inst-step", principal_id: "principal-1" });

    async function runStepup(authTime: number | null) {
      const started = await startStepup(
        {
          db,
          allowLoopback: false,
          now: () => NOW,
          fetchImpl: fakeFetch(),
          resolveHost: publicResolver,
        },
        { userId: "user-1", consoleOrigin: CONSOLE_ORIGIN, instanceId: "inst-step" },
      );
      return completeConnect(
        {
          db,
          vaultKey,
          allowLoopback: false,
          now: () => NOW + 5000,
          fetchImpl: fakeFetch({
            token: {
              access_token: "nt_step_access",
              refresh_token: "rt_step_refresh",
              token_type: "Bearer",
              expires_in: 900,
              ...(authTime === null ? {} : { auth_time: authTime }),
            },
          }),
          resolveHost: publicResolver,
        },
        {
          userId: "user-1",
          sessionId: seeded.sessionId,
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "code-step", state: started.state, iss: API_ORIGIN }),
          nonceCookie: started.nonce,
        },
      );
    }

    await expect(runStepup(Math.floor(NOW / 1000) - 1)).rejects.toMatchObject({
      code: "stale_auth",
    });
    await expect(runStepup(null)).rejects.toMatchObject({ code: "stale_auth" });

    const session = await db
      .prepare("SELECT fresh_auth_at, fresh_auth_instance_id FROM console_session WHERE id = ?")
      .bind(seeded.sessionId)
      .first<{ fresh_auth_at: number; fresh_auth_instance_id: string | null }>();
    expect(session?.fresh_auth_at).toBe(NOW);
    expect(session?.fresh_auth_instance_id).toBe("inst-other");
    const row = await getInstance(db, "inst-step");
    if (row?.refresh_token_enc !== null && row?.refresh_token_enc !== undefined) {
      expect(await decryptToken(vaultKey, row.refresh_token_enc, row.id, "refresh")).toBe("rt_old");
    }
  });

  test("refuses with identity_unavailable when /api/v1/me fails or lacks principal.id", async () => {
    const started = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    await expect(
      completeConnect(
        {
          db,
          vaultKey,
          allowLoopback: false,
          now: () => NOW + 1000,
          fetchImpl: fakeFetch({ me: new Response("nope", { status: 500 }) }),
          resolveHost: publicResolver,
        },
        {
          userId: null,
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "c", state: started.state, iss: API_ORIGIN }),
          nonceCookie: started.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "identity_unavailable" });
    expect(await getPending(db, started.state)).toBeNull();

    const second = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl: fakeFetch(),
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: API_ORIGIN },
    );
    await expect(
      completeConnect(
        {
          db,
          vaultKey,
          allowLoopback: false,
          now: () => NOW + 1000,
          fetchImpl: fakeFetch({ me: { principal: { name: "No id" } } }),
          resolveHost: publicResolver,
        },
        {
          userId: null,
          consoleOrigin: CONSOLE_ORIGIN,
          query: new URLSearchParams({ code: "c", state: second.state, iss: API_ORIGIN }),
          nonceCookie: second.nonce,
        },
      ),
    ).rejects.toMatchObject({ code: "identity_unavailable" });
    const users = await db.prepare("SELECT COUNT(*) AS count FROM console_user").first<{
      count: number;
    }>();
    expect(Number(users?.count ?? 0)).toBe(0);
  });

  test("sign-in retries https://api.<host> when discovery fails on a non-api origin", async () => {
    const calls: string[] = [];
    const fetchImpl = (async (input: string | URL | Request) => {
      const url = String(input instanceof Request ? input.url : input);
      calls.push(url);
      if (url === "https://noite.now/.well-known/oauth-authorization-server") {
        return new Response("not found", { status: 404 });
      }
      if (url === "https://api.noite.now/.well-known/oauth-authorization-server") {
        return Response.json({
          issuer: "https://api.noite.now",
          authorization_endpoint: "https://api.noite.now/oauth/authorize",
          token_endpoint: "https://api.noite.now/oauth/token",
          revocation_endpoint: "https://api.noite.now/oauth/revoke",
        });
      }
      throw new Error(`Unexpected fetch ${url}`);
    }) as typeof fetch;
    const started = await startSignin(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl,
        resolveHost: publicResolver,
      },
      { consoleOrigin: CONSOLE_ORIGIN, rawUrl: "noite.now" },
    );
    expect(calls).toEqual([
      "https://noite.now/.well-known/oauth-authorization-server",
      "https://api.noite.now/.well-known/oauth-authorization-server",
    ]);
    const pending = await getPending(db, started.state);
    expect(pending?.api_origin).toBe("https://api.noite.now");
    expect(pending?.display_name).toBe("noite.now");
    expect(pending?.return_to).toBe("/");
    expect(new URL(started.authorizeUrl).origin).toBe("https://api.noite.now");
  });

  test("connect retries https://api.<host> when discovery fails on a non-api origin", async () => {
    const calls: string[] = [];
    const fetchImpl = (async (input: string | URL | Request) => {
      const url = String(input instanceof Request ? input.url : input);
      calls.push(url);
      if (url === "https://noite.now/.well-known/oauth-authorization-server") {
        return new Response("not found", { status: 404 });
      }
      if (url === "https://api.noite.now/.well-known/oauth-authorization-server") {
        return Response.json({
          issuer: "https://api.noite.now",
          authorization_endpoint: "https://api.noite.now/oauth/authorize",
          token_endpoint: "https://api.noite.now/oauth/token",
          revocation_endpoint: "https://api.noite.now/oauth/revoke",
        });
      }
      throw new Error(`Unexpected fetch ${url}`);
    }) as typeof fetch;
    await seedConsoleUser("user-1");
    const started = await startConnect(
      {
        db,
        allowLoopback: false,
        now: () => NOW,
        fetchImpl,
        resolveHost: publicResolver,
      },
      { userId: "user-1", consoleOrigin: CONSOLE_ORIGIN, rawUrl: "noite.now" },
    );
    expect(calls).toEqual([
      "https://noite.now/.well-known/oauth-authorization-server",
      "https://api.noite.now/.well-known/oauth-authorization-server",
    ]);
    const pending = await getPending(db, started.state);
    expect(pending?.api_origin).toBe("https://api.noite.now");
    expect(pending?.display_name).toBe("noite.now");
    expect(new URL(started.authorizeUrl).origin).toBe("https://api.noite.now");
  });

  test("disconnecting the last instance deletes the console user and every session", async () => {
    await seedConsoleUser("user-1");
    const first = await createConsoleSession(db, "user-1", NOW);
    const second = await createConsoleSession(db, "user-1", NOW);
    await seedInstanceFor("user-1", { id: "inst-last", signin_enabled: 1 });
    const result = await disconnectInstance(
      { db, vaultKey, allowLoopback: false, now: () => NOW + 1000, fetchImpl: fakeFetch() },
      { userId: "user-1", instanceId: "inst-last" },
    );
    expect(result).toEqual({ instance: null, signedOut: true });
    const counts = await db
      .prepare(
        `SELECT
           (SELECT COUNT(*) FROM console_user) AS users,
           (SELECT COUNT(*) FROM console_session) AS sessions,
           (SELECT COUNT(*) FROM instance) AS instances`,
      )
      .first<{ users: number; sessions: number; instances: number }>();
    expect(counts).toEqual({ users: 0, sessions: 0, instances: 0 });
    expect(first.token).not.toBe(second.token);
  });

  test("disconnecting one of several instances deletes it and keeps the account", async () => {
    await seedConsoleUser("user-1");
    const session = await createConsoleSession(db, "user-1", NOW, {
      freshAuthInstanceId: "inst-b",
    });
    await seedInstanceFor("user-1", { id: "inst-a", signin_enabled: 1 });
    await seedInstanceFor("user-1", {
      id: "inst-b",
      principal_id: "principal-2",
      signin_enabled: 1,
      api_origin: "https://api2.example.com",
    });
    const result = await disconnectInstance(
      { db, vaultKey, allowLoopback: false, now: () => NOW + 1000, fetchImpl: fakeFetch() },
      { userId: "user-1", instanceId: "inst-a" },
    );
    expect(result).toEqual({ instance: null, signedOut: false });
    expect(await getInstance(db, "inst-a")).toBeNull();
    expect(await getInstance(db, "inst-b")).not.toBeNull();
    const row = await db
      .prepare("SELECT COUNT(*) AS count FROM console_user WHERE id = ?")
      .bind("user-1")
      .first<{ count: number }>();
    expect(Number(row?.count)).toBe(1);
    const sessionRow = await db
      .prepare("SELECT COUNT(*) AS count FROM console_session WHERE id = ?")
      .bind(session.info.session.id)
      .first<{ count: number }>();
    expect(Number(sessionRow?.count)).toBe(1);
  });

  test("disconnecting the last sign-in instance while another remains is refused", async () => {
    await seedConsoleUser("user-1");
    await seedInstanceFor("user-1", { id: "inst-a", signin_enabled: 1 });
    await seedInstanceFor("user-1", {
      id: "inst-b",
      principal_id: "principal-2",
      signin_enabled: 0,
      api_origin: "https://api2.example.com",
    });
    await expect(
      disconnectInstance(
        { db, vaultKey, allowLoopback: false, now: () => NOW + 1000, fetchImpl: fakeFetch() },
        { userId: "user-1", instanceId: "inst-a" },
      ),
    ).rejects.toMatchObject({ code: "last_signin_instance" });
    expect(await getInstance(db, "inst-a")).not.toBeNull();
    expect(await getInstance(db, "inst-b")).not.toBeNull();

    await setInstanceSignin(
      { db, now: () => NOW + 2000 },
      { userId: "user-1", instanceId: "inst-b", enabled: true },
    );
    const result = await disconnectInstance(
      { db, vaultKey, allowLoopback: false, now: () => NOW + 3000, fetchImpl: fakeFetch() },
      { userId: "user-1", instanceId: "inst-a" },
    );
    expect(result.signedOut).toBe(false);
    expect(await getInstance(db, "inst-a")).toBeNull();
    expect((await getInstance(db, "inst-b"))?.signin_enabled).toBe(1);
  });

  test("sign-in toggle route accepts only fresh auth from an enabled sign-in instance", async () => {
    await seedConsoleUser("user-1");
    await seedInstanceFor("user-1", { id: "inst-a", signin_enabled: 1 });
    await seedInstanceFor("user-1", {
      id: "inst-b",
      principal_id: "principal-2",
      signin_enabled: 0,
      api_origin: "https://api2.example.com",
    });
    const callPatch = async (
      instanceId: string,
      freshAuthInstanceId: string,
      enabled: boolean,
    ): Promise<Response> => {
      const request = new Request(`https://app.noite.now/api/instances/${instanceId}`, {
        method: "PATCH",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ signinEnabled: enabled }),
      });
      const headers = new Headers(request.headers);
      headers.set("origin", CONSOLE_ORIGIN);
      headers.set("x-noite-console", "1");
      const wrapped = new Proxy(request, {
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
      const context = {
        req: {
          raw: wrapped,
          url: wrapped.url,
          method: "PATCH",
          param: (name: string) => (name === "id" ? instanceId : undefined),
        },
        env: { DB: db, CONSOLE_ORIGIN },
        json: (body: unknown, status = 200, responseHeaders: HeadersInit = {}) =>
          Response.json(body, { status, headers: responseHeaders }),
      };
      return t.run(async () => {
        const now = Date.now();
        const info: ConsoleSessionInfo = {
          user: { id: "user-1", name: "Ada", email: "ada@example.com" },
          session: {
            id: "session-1",
            createdAt: new Date(now).toISOString(),
            expiresAt: new Date(now + 60_000).toISOString(),
            freshAuthAt: new Date(now - 1000).toISOString(),
            freshAuthInstanceId,
          },
        };
        setConsoleSession(info);
        return patchInstanceSignin(context as never) as Promise<Response>;
      });
    };

    const wrongInstance = await callPatch("inst-b", "inst-b", true);
    expect(wrongInstance.status).toBe(403);
    expect(await wrongInstance.json()).toMatchObject({ code: "fresh_auth_required" });

    const lastDisable = await callPatch("inst-a", "inst-a", false);
    expect(lastDisable.status).toBe(409);
    expect(await lastDisable.json()).toMatchObject({ code: "last_signin_instance" });

    const enabledB = await callPatch("inst-b", "inst-a", true);
    expect(enabledB.status).toBe(200);
    expect((await getInstance(db, "inst-b"))?.signin_enabled).toBe(1);

    const disabledA = await callPatch("inst-a", "inst-b", false);
    expect(disabledA.status).toBe(200);
    expect((await getInstance(db, "inst-a"))?.signin_enabled).toBe(0);

    const lastAgain = await callPatch("inst-b", "inst-b", false);
    expect(lastAgain.status).toBe(409);
    expect(await lastAgain.json()).toMatchObject({ code: "last_signin_instance" });
  });

  test("rename route updates displayName without step-up and validates input and ownership", async () => {
    await seedConsoleUser("user-1");
    await seedConsoleUser("user-2");
    await seedInstanceFor("user-1", { id: "inst-a", signin_enabled: 1 });
    await seedInstanceFor("user-2", {
      id: "inst-foreign",
      principal_id: "principal-2",
      api_origin: "https://api2.example.com",
    });
    const runPatch = async (
      instanceId: string,
      body: Record<string, unknown>,
      options: { freshAuthInstanceId?: string | null; freshAuthAt?: number; userId?: string } = {},
    ): Promise<Response> => {
      const request = new Request(`https://app.noite.now/api/instances/${instanceId}`, {
        method: "PATCH",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
      });
      const headers = new Headers(request.headers);
      headers.set("origin", CONSOLE_ORIGIN);
      headers.set("x-noite-console", "1");
      const wrapped = new Proxy(request, {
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
      const context = {
        req: {
          raw: wrapped,
          url: wrapped.url,
          method: "PATCH",
          param: (name: string) => (name === "id" ? instanceId : undefined),
        },
        env: { DB: db, CONSOLE_ORIGIN },
        json: (body: unknown, status = 200, responseHeaders: HeadersInit = {}) =>
          Response.json(body, { status, headers: responseHeaders }),
      };
      return t.run(async () => {
        const now = Date.now();
        const info: ConsoleSessionInfo = {
          user: { id: options.userId ?? "user-1", name: "Ada", email: "ada@example.com" },
          session: {
            id: "session-1",
            createdAt: new Date(now).toISOString(),
            expiresAt: new Date(now + 60_000).toISOString(),
            freshAuthAt: new Date(options.freshAuthAt ?? now - 10 * 60_000).toISOString(),
            freshAuthInstanceId: options.freshAuthInstanceId ?? null,
          },
        };
        setConsoleSession(info);
        return patchInstanceSignin(context as never) as Promise<Response>;
      });
    };

    const renamed = await runPatch("inst-a", { displayName: "  My Noite  " });
    expect(renamed.status).toBe(200);
    expect(await renamed.json()).toMatchObject({ instance: { displayName: "My Noite" } });
    expect((await getInstance(db, "inst-a"))?.display_name).toBe("My Noite");

    const empty = await runPatch("inst-a", { displayName: "   " });
    expect(empty.status).toBe(400);
    const tooLong = await runPatch("inst-a", { displayName: "x".repeat(81) });
    expect(tooLong.status).toBe(400);
    const missing = await runPatch("inst-a", {});
    expect(missing.status).toBe(400);
    const foreign = await runPatch("inst-foreign", { displayName: "Mine" });
    expect(foreign.status).toBe(404);
    expect((await getInstance(db, "inst-foreign"))?.display_name).toBe("Production");

    const gated = await runPatch("inst-a", { displayName: "Gated", signinEnabled: true });
    expect(gated.status).toBe(403);
    expect((await getInstance(db, "inst-a"))?.display_name).not.toBe("Gated");
  });

  test("sign-in toggle enables another instance and refuses disabling the last sign-in instance", async () => {
    await seedConsoleUser("user-1");
    await seedInstanceFor("user-1", { id: "inst-a", signin_enabled: 1 });
    await seedInstanceFor("user-1", {
      id: "inst-b",
      principal_id: "principal-2",
      signin_enabled: 0,
      api_origin: "https://api2.example.com",
    });
    await expect(
      setInstanceSignin(
        { db, now: () => NOW + 1000 },
        { userId: "user-1", instanceId: "inst-a", enabled: false },
      ),
    ).rejects.toMatchObject({ code: "last_signin_instance" });
    const enabledB = await setInstanceSignin(
      { db, now: () => NOW + 2000 },
      { userId: "user-1", instanceId: "inst-b", enabled: true },
    );
    expect(enabledB.signin_enabled).toBe(1);
    expect((await getInstance(db, "inst-b"))?.signin_enabled).toBe(1);
    const disabledA = await setInstanceSignin(
      { db, now: () => NOW + 3000 },
      { userId: "user-1", instanceId: "inst-a", enabled: false },
    );
    expect(disabledA.signin_enabled).toBe(0);
    expect((await getInstance(db, "inst-a"))?.signin_enabled).toBe(0);
    await expect(
      setInstanceSignin(
        { db, now: () => NOW + 4000 },
        { userId: "user-1", instanceId: "inst-b", enabled: false },
      ),
    ).rejects.toMatchObject({ code: "last_signin_instance" });
  });

  test("parseRunnerMe requires principal.id and keeps identity nullable", () => {
    expect(
      parseRunnerMe({
        principal: { id: "p1", name: null, admin: false },
        identity: null,
        scopes: ["project:read"],
      }),
    ).toEqual({
      principal: { id: "p1", name: null, admin: false },
      identity: null,
      scopes: ["project:read"],
    });
    expect(() => parseRunnerMe({ principal: {} })).toThrow(
      expect.objectContaining({ code: "identity_unavailable" }),
    );
    expect(sanitizeReturnTo("//evil.example", "/instances")).toBe("/instances");
    expect(sanitizeReturnTo("https://evil.example", "/instances")).toBe("/instances");
    expect(sanitizeReturnTo("/.//evil.example", "/instances")).toBe("/instances");
    expect(sanitizeReturnTo("/..//evil.example", "/instances")).toBe("/instances");
    expect(sanitizeReturnTo("/.\\/evil.example", "/instances")).toBe("/instances");
    expect(sanitizeReturnTo("/i/x?y=1#z", "/instances")).toBe("/i/x?y=1#z");
  });

  test("fetchRunnerMe sends the bearer token and refuses non-200", async () => {
    let auth: string | null = null;
    const me = await fetchRunnerMe(
      (async (input: string | URL | Request, init?: RequestInit) => {
        auth = new Headers(init?.headers).get("authorization");
        expect(String(input)).toBe(`${API_ORIGIN}/api/v1/me`);
        return Response.json(DEFAULT_ME);
      }) as typeof fetch,
      API_ORIGIN,
      "nt_token",
    );
    expect(auth).toBe("Bearer nt_token");
    expect(me.principal.id).toBe("principal-1");
    await expect(
      fetchRunnerMe(
        (async () => new Response("forbidden", { status: 403 })) as unknown as typeof fetch,
        API_ORIGIN,
        "nt_token",
      ),
    ).rejects.toMatchObject({ code: "identity_unavailable" });
  });
});
