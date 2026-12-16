// Connect-flow validation: origin rules, SSRF fencing, discovery issuer and
// endpoint origin pins, callback state/nonce/owner/expiry checks, the
// browser-binding cookie, offline-access requirement, and token encryption.

import { afterAll, beforeAll, beforeEach, describe, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import { SCOPES } from "../scopes.ts";
import {
  completeConnect,
  parseDiscovery,
  PENDING_TTL_MS,
  serializeOAuthNonceCookie,
  startConnect,
  validateCallbackQuery,
} from "./connect.ts";
import { ConsoleError, isConsoleError } from "./errors.ts";
import { assertPublicInstanceTarget, normalizeInstanceOrigin } from "./origins.ts";
import { getInstance, getPending } from "./store.ts";
import { decryptToken, importVaultKey, s256CodeChallenge } from "./vault.ts";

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

afterAll(async () => {
  await t.dispose();
});

function fakeFetch(
  options: {
    token?: Record<string, unknown> | Response;
    discovery?: unknown;
    onToken?: (body: URLSearchParams, init?: RequestInit) => void;
    calls?: string[];
  } = {},
): typeof fetch {
  return (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input instanceof Request ? input.url : input);
    options.calls?.push(url);
    if (url.endsWith("/.well-known/oauth-authorization-server")) {
      return Response.json(options.discovery ?? DISCOVERY);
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
        },
      );
    }
    throw new Error(`Unexpected fetch ${url}`);
  }) as typeof fetch;
}

const publicResolver = async (): Promise<string[]> => ["93.184.216.34"];

async function startedFlow(
  options: { consoleOrigin?: string; userId?: string; fetchImpl?: typeof fetch } = {},
) {
  return startConnect(
    {
      db,
      allowLoopback: false,
      now: () => NOW,
      fetchImpl: options.fetchImpl ?? fakeFetch(),
      resolveHost: publicResolver,
    },
    {
      userId: options.userId ?? "user-1",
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
    expect(cookie).toContain(`noite_oauth_nonce=${started.nonce}`);
    expect(cookie).toContain("HttpOnly");
    expect(cookie).toContain("SameSite=Lax");
    expect(cookie).toContain("Secure");
    expect(cookie).toContain(`Max-Age=${PENDING_TTL_MS / 1000}`);
    expect(cookie).not.toContain("Domain=");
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
