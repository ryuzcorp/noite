// Global single-flight refresh: the D1 lease elects one refresher across
// isolates, losers wait and re-read the rotated access token, stale leases
// expire, invalid_grant/lost responses clear the vault and demand a
// reconnect instead of ever reusing a possibly rotated refresh token.

import { afterAll, beforeAll, beforeEach, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import { ConsoleError } from "./errors.ts";
import {
  ACCESS_REFRESH_SKEW_MS,
  DEFAULT_LEASE_TTL_MS,
  ensureAccessToken,
  type RefreshOptions,
} from "./refresh.ts";
import { getInstance, insertConnectedInstance, insertConsoleUser } from "./store.ts";
import { decryptToken, encryptToken, importVaultKey } from "./vault.ts";

const NOW = 1_800_000_000_000;
const TOKEN_B64 = btoa(String.fromCharCode(...new Uint8Array(32).fill(11)));
const INSTANCE_ID = "inst-1";
const TOKEN_ENDPOINT = "https://api.example.com/oauth/token";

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
    accessToken?: string;
    refreshToken?: string;
    accessExpiresAt?: number;
    scope?: string;
  } = {},
): Promise<void> {
  const accessToken = options.accessToken ?? "nt_access_1";
  const refreshToken = options.refreshToken ?? "rt_refresh_1";
  await db
    .prepare(
      `INSERT OR IGNORE INTO console_user (id, display_name, email, created_at, last_seen_at)
       VALUES ('user-1', 'Ada', 'ada@example.com', ?, ?)`,
    )
    .bind(NOW, NOW)
    .run();
  await insertConnectedInstance(db, {
    id: INSTANCE_ID,
    ownerUserId: "user-1",
    principalId: "principal-1",
    kind: "connected",
    displayName: "Production",
    apiOrigin: "https://api.example.com",
    issuer: "https://api.example.com",
    authorizationEndpoint: "https://api.example.com/oauth/authorize",
    tokenEndpoint: TOKEN_ENDPOINT,
    revocationEndpoint: "https://api.example.com/oauth/revoke",
    clientId: "https://app.noite.now",
    scope: options.scope ?? "project:read",
    accessTokenEnc: await encryptToken(vaultKey, accessToken, INSTANCE_ID, "access"),
    accessExpiresAt: options.accessExpiresAt ?? NOW + 10 * 60_000,
    refreshTokenEnc: await encryptToken(vaultKey, refreshToken, INSTANCE_ID, "refresh"),
    now: NOW,
  });
}

function runtime(fetchImpl: typeof fetch, overrides: Partial<RefreshOptions> = {}): RefreshOptions {
  return {
    db,
    vaultKey,
    fetchImpl,
    now: () => NOW,
    leaseTtlMs: 500,
    leaseWaitMs: 5_000,
    pollMs: 5,
    ...overrides,
  };
}

const gate = () => Promise.withResolvers<void>();

test("a fresh access token returns without touching the token endpoint", async () => {
  await seed({ accessExpiresAt: NOW + ACCESS_REFRESH_SKEW_MS + 10_000 });
  let calls = 0;
  const result = await ensureAccessToken(
    runtime((async () => {
      calls += 1;
      throw new Error("should not fetch");
    }) as unknown as typeof fetch),
    INSTANCE_ID,
  );
  expect(result.accessToken).toBe("nt_access_1");
  expect(calls).toBe(0);
});

test("concurrent refreshes elect one leader through the D1 lease", async () => {
  await seed({ accessExpiresAt: NOW - 1 });
  const started = gate();
  const release = gate();
  let tokenCalls = 0;
  const bodies: string[] = [];
  const fetchImpl = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url === TOKEN_ENDPOINT) {
      tokenCalls += 1;
      const body = typeof init?.body === "string" ? init.body : "";
      bodies.push(body);
      started.resolve();
      await release.promise;
      return Response.json({
        access_token: "nt_access_2",
        refresh_token: "rt_refresh_2",
        token_type: "Bearer",
        expires_in: 900,
        scope: "project:read project:deploy",
      });
    }
    throw new Error(`Unexpected fetch ${url}`);
  }) as typeof fetch;
  const options = runtime(fetchImpl);
  const pending = Array.from({ length: 6 }, () => ensureAccessToken(options, INSTANCE_ID));
  await started.promise;
  release.resolve();
  const results = await Promise.all(pending);
  expect(tokenCalls).toBe(1);
  expect(bodies).toHaveLength(1);
  const params = new URLSearchParams(bodies[0] ?? "");
  expect(params.get("grant_type")).toBe("refresh_token");
  expect(params.get("refresh_token")).toBe("rt_refresh_1");
  expect(params.get("client_id")).toBe("https://app.noite.now");
  expect(params.get("resource")).toBe("noite:instance");
  for (const result of results) {
    expect(result.accessToken).toBe("nt_access_2");
  }
  const row = await getInstance(db, INSTANCE_ID);
  expect(row?.status).toBe("ok");
  expect(row?.scope).toBe("project:read project:deploy");
  expect(row?.refresh_lease_owner).toBeNull();
  expect(row?.refresh_lease_until).toBeNull();
  if (row?.refresh_token_enc !== null && row?.refresh_token_enc !== undefined) {
    expect(await decryptToken(vaultKey, row.refresh_token_enc, INSTANCE_ID, "refresh")).toBe(
      "rt_refresh_2",
    );
  }
});

test("a 401 retry with a stale token refreshes once and returns the replacement", async () => {
  await seed({ accessToken: "nt_old", accessExpiresAt: NOW + 10 * 60_000 });
  const started = gate();
  const release = gate();
  let tokenCalls = 0;
  const options = runtime((async (input: string | URL | Request) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url === TOKEN_ENDPOINT) {
      tokenCalls += 1;
      started.resolve();
      await release.promise;
      return Response.json({
        access_token: "nt_new",
        refresh_token: "rt_new",
        token_type: "Bearer",
        expires_in: 900,
      });
    }
    throw new Error(`Unexpected fetch ${url}`);
  }) as typeof fetch);
  const pending = Array.from({ length: 4 }, () =>
    ensureAccessToken(options, INSTANCE_ID, { staleAccessToken: "nt_old" }),
  );
  await started.promise;
  release.resolve();
  const results = await Promise.all(pending);
  expect(tokenCalls).toBe(1);
  for (const result of results) {
    expect(result.accessToken).toBe("nt_new");
  }

  // A stale token that was already replaced returns the stored token with no
  // further refresh and no token reuse.
  let extra = 0;
  const stored = await ensureAccessToken(
    runtime((async () => {
      extra += 1;
      throw new Error("should not fetch");
    }) as unknown as typeof fetch),
    INSTANCE_ID,
    { staleAccessToken: "nt_old" },
  );
  expect(stored.accessToken).toBe("nt_new");
  expect(extra).toBe(0);
});

test("an expired lease is taken over, while a live lease makes waiters give up", async () => {
  await seed({ accessExpiresAt: NOW - 1 });
  await db
    .prepare("UPDATE instance SET refresh_lease_until = ?, refresh_lease_owner = ? WHERE id = ?")
    .bind(NOW - 1, "dead-isolate", INSTANCE_ID)
    .run();
  let calls = 0;
  const taken = await ensureAccessToken(
    runtime((async () => {
      calls += 1;
      return Response.json({
        access_token: "nt_takeover",
        refresh_token: "rt_takeover",
        token_type: "Bearer",
        expires_in: 900,
      });
    }) as unknown as typeof fetch),
    INSTANCE_ID,
  );
  expect(taken.accessToken).toBe("nt_takeover");
  expect(calls).toBe(1);

  // Live lease held by another isolate: use a fake clock so the wait budget
  // expires deterministically without a wall-clock sleep.
  await t.reset();
  await seed({ accessExpiresAt: NOW - 1 });
  await db
    .prepare("UPDATE instance SET refresh_lease_until = ?, refresh_lease_owner = ? WHERE id = ?")
    .bind(NOW + 10_000, "other-isolate", INSTANCE_ID)
    .run();
  let clock = NOW;
  let busyCalls = 0;
  const error = await ensureAccessToken(
    runtime(
      (async () => {
        busyCalls += 1;
        throw new Error("should not fetch");
      }) as unknown as typeof fetch,
      {
        now: () => clock,
        sleep: async (ms) => {
          clock += ms;
        },
        leaseWaitMs: 100,
        pollMs: 25,
      },
    ),
    INSTANCE_ID,
  ).catch((caught: unknown) => caught);
  expect(error).toBeInstanceOf(ConsoleError);
  if (error instanceof ConsoleError) {
    expect(error.code).toBe("refresh_busy");
    expect(error.status).toBe(503);
  }
  expect(busyCalls).toBe(0);
});

test("invalid_grant marks needs_reconnect, clears tokens, and never retries the same token", async () => {
  await seed({ accessExpiresAt: NOW - 1 });
  let tokenCalls = 0;
  const options = runtime((async () => {
    tokenCalls += 1;
    return new Response(JSON.stringify({ error: "invalid_grant" }), {
      status: 400,
      headers: { "content-type": "application/json" },
    });
  }) as unknown as typeof fetch);
  const error = await ensureAccessToken(options, INSTANCE_ID).catch((caught: unknown) => caught);
  expect(error).toBeInstanceOf(ConsoleError);
  if (error instanceof ConsoleError) {
    expect(error.code).toBe("needs_reconnect");
    expect(error.status).toBe(409);
  }
  expect(tokenCalls).toBe(1);
  const row = await getInstance(db, INSTANCE_ID);
  expect(row?.status).toBe("needs_reconnect");
  expect(row?.access_token_enc).toBeNull();
  expect(row?.refresh_token_enc).toBeNull();

  const again = await ensureAccessToken(options, INSTANCE_ID).catch((caught: unknown) => caught);
  expect(again).toBeInstanceOf(ConsoleError);
  if (again instanceof ConsoleError) {
    expect(again.code).toBe("needs_reconnect");
  }
  expect(tokenCalls).toBe(1);
});

test("a lost token response clears the vault instead of replaying the rotated token", async () => {
  await seed({ accessExpiresAt: NOW - 1 });
  let tokenCalls = 0;
  const options = runtime((async () => {
    tokenCalls += 1;
    throw new Error("socket hang up");
  }) as unknown as typeof fetch);
  const error = await ensureAccessToken(options, INSTANCE_ID).catch((caught: unknown) => caught);
  expect(error).toBeInstanceOf(ConsoleError);
  if (error instanceof ConsoleError) {
    expect(error.code).toBe("needs_reconnect");
  }
  expect(tokenCalls).toBe(1);
  const row = await getInstance(db, INSTANCE_ID);
  expect(row?.status).toBe("needs_reconnect");
  expect(row?.refresh_token_enc).toBeNull();
  expect(row?.access_token_enc).toBeNull();

  const again = await ensureAccessToken(options, INSTANCE_ID).catch((caught: unknown) => caught);
  expect(again).toBeInstanceOf(ConsoleError);
  expect(tokenCalls).toBe(1);
});

test("the default lease is about 30 s and an expired lease cannot write rotated tokens", async () => {
  expect(DEFAULT_LEASE_TTL_MS).toBe(30_000);
  await seed({ accessExpiresAt: NOW - 1 });
  let clock = NOW;
  let tokenCalls = 0;
  const options = runtime(
    (async (input: string | URL | Request) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url === TOKEN_ENDPOINT) {
        tokenCalls += 1;
        // Overrun the lease between claim and final write.
        clock = NOW + 30_000 + 1;
        return Response.json({
          access_token: "nt_late",
          refresh_token: "rt_late",
          token_type: "Bearer",
          expires_in: 900,
        });
      }
      throw new Error(`Unexpected fetch ${url}`);
    }) as typeof fetch,
    { now: () => clock, leaseTtlMs: 30_000 },
  );
  const error = await ensureAccessToken(options, INSTANCE_ID).catch((caught: unknown) => caught);
  expect(error).toBeInstanceOf(ConsoleError);
  if (error instanceof ConsoleError) {
    expect(error.code).toBe("refresh_lease_lost");
    expect(error.status).toBe(503);
  }
  expect(tokenCalls).toBe(1);
  const row = await getInstance(db, INSTANCE_ID);
  expect(row?.status).toBe("ok");
  if (row?.refresh_token_enc !== null && row?.refresh_token_enc !== undefined) {
    expect(await decryptToken(vaultKey, row.refresh_token_enc, INSTANCE_ID, "refresh")).toBe(
      "rt_refresh_1",
    );
  }
});
