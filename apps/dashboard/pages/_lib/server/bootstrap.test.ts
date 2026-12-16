// Bootstrap gate tests: the setup token is checked server-side and the
// atomic single-slot claim closes sign-up after the first account. WebAuthn
// verification is faked at the test boundary (the production after-verify
// callback is exercised directly with a fake internal adapter that writes
// the user row into the test D1).

import { afterAll, beforeAll, beforeEach, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import authConfig, { consolePasskeyOptions } from "../../../auth.ts";
import {
  checkBootstrapAllowed,
  claimBootstrapSlot,
  parseSetupContext,
  setupTokenConfigured,
  timingSafeEqualText,
} from "./bootstrap.ts";

const SETUP_TOKEN = "setup-token-secret-123";

let t: TestEnv;
let db: D1Database;

beforeAll(async () => {
  t = await createTestEnv();
  db = t.env["DB"] as D1Database;
});

beforeEach(async () => {
  await t.reset();
});

afterAll(async () => {
  await t.dispose();
});

function context(overrides: Partial<{ email: string; name: string; setupToken: string }> = {}) {
  return JSON.stringify({
    email: overrides.email ?? "ada@example.com",
    name: overrides.name ?? "Ada",
    setupToken: overrides.setupToken ?? SETUP_TOKEN,
  });
}

function fakeVerificationContext() {
  const created: Array<{ id: string; email: string; name: string }> = [];
  const ctx = {
    context: {
      internalAdapter: {
        createUser: async (user: { email: string; name: string; emailVerified: boolean }) => {
          const id = crypto.randomUUID();
          await db
            .prepare(
              "INSERT INTO user (id, name, email, emailVerified, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(id, user.name, user.email, user.emailVerified ? 1 : 0, Date.now(), Date.now())
            .run();
          created.push({ email: user.email, id, name: user.name });
          return { id, ...user };
        },
      },
    },
  };
  return { created, ctx };
}

async function userCount(): Promise<number> {
  const row = await db.prepare("SELECT COUNT(*) AS count FROM user").first<{ count: number }>();
  return Number(row?.count ?? 0);
}

async function bootstrapClaim(): Promise<string | null> {
  const row = await db
    .prepare("SELECT value FROM console_meta WHERE key = 'bootstrap_owner'")
    .first<{ value: string }>();
  return row?.value ?? null;
}

test("setup context parsing and constant-time token comparison", () => {
  expect(parseSetupContext(context())).toEqual({
    email: "ada@example.com",
    name: "Ada",
    setupToken: SETUP_TOKEN,
  });
  expect(parseSetupContext("not json")).toBeNull();
  expect(parseSetupContext(context({ email: "nope" }))).toBeNull();
  expect(timingSafeEqualText("abc", "abc")).toBe(true);
  expect(timingSafeEqualText("abc", "abd")).toBe(false);
  expect(timingSafeEqualText("abc", "abcd")).toBe(false);
  expect(setupTokenConfigured("")).toBeNull();
  expect(setupTokenConfigured(SETUP_TOKEN)).toBe(SETUP_TOKEN);
});

test("wrong setup tokens are refused before issuing registration options", async () => {
  const options = consolePasskeyOptions({ DB: db, CONSOLE_SETUP_TOKEN: SETUP_TOKEN });
  const resolveUser = options.registration?.resolveUser;
  expect(resolveUser).toBeDefined();
  if (!resolveUser) {
    return;
  }
  await expect(
    resolveUser({
      ctx: fakeVerificationContext().ctx as never,
      context: context({ setupToken: "wrong-token" }),
    }),
  ).rejects.toMatchObject({ body: { code: "invalid_setup_token" } });
  const ok = await resolveUser({
    ctx: fakeVerificationContext().ctx as never,
    context: context(),
  });
  expect(ok).toMatchObject({ name: "ada@example.com", displayName: "Ada" });
  expect(await userCount()).toBe(0);
});

test("a faked passkey verification creates the first user once and closes setup", async () => {
  const options = consolePasskeyOptions({ DB: db, CONSOLE_SETUP_TOKEN: SETUP_TOKEN });
  const afterVerification = options.registration?.afterVerification;
  expect(afterVerification).toBeDefined();
  if (!afterVerification) {
    return;
  }
  const first = fakeVerificationContext();
  const result = await afterVerification({
    ctx: first.ctx as never,
    context: context(),
    verification: { verified: true } as never,
    user: { id: "ignored", name: "ada@example.com", displayName: "Ada" },
    clientData: { id: "cred-1" } as never,
  });
  expect(result?.userId).toBeDefined();
  expect(first.created).toHaveLength(1);
  expect(first.created[0]?.email).toBe("ada@example.com");
  expect(await userCount()).toBe(1);
  expect(await bootstrapClaim()).toBe("ada@example.com");

  // Further bootstrap registrations (even with the right token) are refused
  // and create no user row.
  const second = fakeVerificationContext();
  await expect(
    afterVerification({
      ctx: second.ctx as never,
      context: context({ email: "eve@example.com", name: "Eve" }),
      verification: { verified: true } as never,
      user: { id: "ignored", name: "eve@example.com", displayName: "Eve" },
      clientData: { id: "cred-2" } as never,
    }),
  ).rejects.toMatchObject({ body: { code: "setup_closed" } });
  expect(second.created).toHaveLength(0);
  expect(await userCount()).toBe(1);

  const resolveUser = options.registration?.resolveUser;
  if (resolveUser) {
    await expect(
      resolveUser({
        ctx: fakeVerificationContext().ctx as never,
        context: context({ email: "eve@example.com", name: "Eve" }),
      }),
    ).rejects.toMatchObject({ body: { code: "setup_closed" } });
  }
});

test("wrong token or malformed context through the verify callback stores nothing", async () => {
  const options = consolePasskeyOptions({ DB: db, CONSOLE_SETUP_TOKEN: SETUP_TOKEN });
  const afterVerification = options.registration?.afterVerification;
  if (!afterVerification) {
    throw new Error("missing afterVerification");
  }
  const fake = fakeVerificationContext();
  await expect(
    afterVerification({
      ctx: fake.ctx as never,
      context: context({ setupToken: "wrong" }),
      verification: { verified: true } as never,
      user: { id: "ignored", name: "a", displayName: "A" },
      clientData: { id: "cred" } as never,
    }),
  ).rejects.toMatchObject({ body: { code: "invalid_setup_token" } });
  expect(fake.created).toHaveLength(0);
  expect(await userCount()).toBe(0);
  expect(await bootstrapClaim()).toBeNull();
});

test("atomic slot claim allows exactly one winner", async () => {
  const outcomes = await Promise.all([
    claimBootstrapSlot(db, "a@example.com"),
    claimBootstrapSlot(db, "b@example.com"),
  ]);
  expect(outcomes.filter(Boolean)).toHaveLength(1);
  expect(await bootstrapClaim()).toBeTruthy();
});

test("the auth config disables password auth and sets session/cookie policy", async () => {
  const configFn = authConfig as unknown as (ctx: {
    defaults: Record<string, unknown>;
    env: Record<string, unknown>;
    request: Request;
    dialect: "sqlite";
  }) => Record<string, unknown>;
  const httpsConfig = configFn({
    defaults: { plugins: [] },
    env: { DB: db, CONSOLE_SETUP_TOKEN: SETUP_TOKEN },
    request: new Request("https://app.noite.now/login"),
    dialect: "sqlite",
  });
  expect(httpsConfig["emailAndPassword"]).toEqual({ enabled: false });
  expect(httpsConfig["session"]).toMatchObject({
    expiresIn: 7 * 24 * 60 * 60,
    updateAge: 60 * 60,
    freshAge: 5 * 60,
  });
  expect(httpsConfig["advanced"]).toMatchObject({
    useSecureCookies: true,
    defaultCookieAttributes: { httpOnly: true, path: "/", sameSite: "lax" },
  });
  const plugins = httpsConfig["plugins"] as Array<{ id?: string }>;
  expect(plugins.some((plugin) => plugin.id === "passkey")).toBe(true);

  const httpConfig = configFn({
    defaults: { plugins: [] },
    env: { DB: db, CONSOLE_SETUP_TOKEN: SETUP_TOKEN },
    request: new Request("http://localhost:5173/login"),
    dialect: "sqlite",
  });
  expect(httpConfig["advanced"]).toMatchObject({ useSecureCookies: false });
});

test("checkBootstrapAllowed reads the D1 slot and user table", async () => {
  await expect(
    checkBootstrapAllowed(db, SETUP_TOKEN, parseSetupContext(context())),
  ).resolves.toBeUndefined();
  await expect(checkBootstrapAllowed(db, SETUP_TOKEN, null)).rejects.toMatchObject({
    code: "invalid_setup_request",
  });
});
