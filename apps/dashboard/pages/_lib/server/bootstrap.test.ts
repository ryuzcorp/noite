// Bootstrap and signup gate tests: the first passkey account must use
// NOITE_ADMIN_EMAIL (plus CONSOLE_SETUP_TOKEN when configured), later
// accounts need a one-time invitation or open registration, and console
// roles are stored on the user. WebAuthn verification is faked at the test
// boundary through the exported passkey callbacks (no production bypass).

import { afterAll, beforeAll, beforeEach, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import authConfig, { consolePasskeyOptions } from "../../../auth.ts";
import {
  createInvitation,
  hashInvitationToken,
  isOpenRegistrationEnabled,
  setOpenRegistrationEnabled,
} from "./accounts.ts";
import {
  adminEmailConfigured,
  checkBootstrapAllowed,
  claimBootstrapSlot,
  parseRegistrationContext,
  timingSafeEqualText,
} from "./bootstrap.ts";

const ADMIN_EMAIL = "admin@example.com";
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

function bootstrapContext(
  overrides: Partial<{ email: string; name: string; setupToken: string }> = {},
): string {
  const record: Record<string, string> = {
    mode: "bootstrap",
    email: overrides.email ?? ADMIN_EMAIL,
    name: overrides.name ?? "Ada",
  };
  if (overrides.setupToken !== undefined) {
    record["setupToken"] = overrides.setupToken;
  } else {
    record["setupToken"] = SETUP_TOKEN;
  }
  return JSON.stringify(record);
}

function signupContext(email: string, inviteToken?: string): string {
  return JSON.stringify({
    mode: "signup",
    email,
    name: "Member",
    ...(inviteToken === undefined ? {} : { inviteToken }),
  });
}

function fakeVerificationContext() {
  const created: Array<{ id: string; email: string; name: string; role: string }> = [];
  const ctx = {
    context: {
      internalAdapter: {
        createUser: async (user: {
          email: string;
          name: string;
          emailVerified: boolean;
          role?: string;
        }) => {
          const id = crypto.randomUUID();
          const role = user.role ?? "member";
          await db
            .prepare(
              "INSERT INTO user (id, name, email, emailVerified, role, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(
              id,
              user.name,
              user.email,
              user.emailVerified ? 1 : 0,
              role,
              Date.now(),
              Date.now(),
            )
            .run();
          created.push({ email: user.email, id, name: user.name, role });
          return { id, ...user, role };
        },
      },
    },
  };
  return { created, ctx };
}

async function runAfterVerification(context: string): Promise<{
  result: { userId?: string } | undefined;
  created: Array<{ id: string; email: string; name: string; role: string }>;
}> {
  const options = consolePasskeyOptions({
    DB: db,
    NOITE_ADMIN_EMAIL: ADMIN_EMAIL,
    CONSOLE_SETUP_TOKEN: SETUP_TOKEN,
  });
  const afterVerification = options.registration?.afterVerification;
  if (!afterVerification) {
    throw new Error("missing afterVerification");
  }
  const fake = fakeVerificationContext();
  const result = (await afterVerification({
    ctx: fake.ctx as never,
    context,
    verification: { verified: true } as never,
    user: { id: "ignored", name: "Ada", displayName: "Ada" },
    clientData: { id: "cred" } as never,
  })) as { userId?: string } | undefined;
  return { result, created: fake.created };
}

async function userCount(): Promise<number> {
  const row = await db.prepare("SELECT COUNT(*) AS count FROM user").first<{ count: number }>();
  return Number(row?.count ?? 0);
}

async function bootstrapAdmin(): Promise<void> {
  const first = await runAfterVerification(bootstrapContext());
  expect(first.created).toHaveLength(1);
}

test("registration context parsing, admin email validation, and constant-time compare", () => {
  expect(parseRegistrationContext(bootstrapContext())).toEqual({
    email: ADMIN_EMAIL,
    name: "Ada",
    setupToken: SETUP_TOKEN,
    inviteToken: "",
    mode: "bootstrap",
  });
  expect(parseRegistrationContext("not json")).toBeNull();
  expect(parseRegistrationContext(bootstrapContext({ email: "nope" }))).toBeNull();
  expect(adminEmailConfigured({ NOITE_ADMIN_EMAIL: " Admin@Example.COM " })).toBe(ADMIN_EMAIL);
  expect(adminEmailConfigured({ NOITE_ADMIN_EMAIL: "nope" })).toBeNull();
  expect(adminEmailConfigured({})).toBeNull();
  expect(timingSafeEqualText("abc", "abc")).toBe(true);
  expect(timingSafeEqualText("abc", "abd")).toBe(false);
  expect(timingSafeEqualText("abc", "abcd")).toBe(false);
});

test("bootstrap is refused for a non-admin email", async () => {
  const options = consolePasskeyOptions({
    DB: db,
    NOITE_ADMIN_EMAIL: ADMIN_EMAIL,
    CONSOLE_SETUP_TOKEN: SETUP_TOKEN,
  });
  const resolveUser = options.registration?.resolveUser;
  expect(resolveUser).toBeDefined();
  if (!resolveUser) {
    return;
  }
  await expect(
    resolveUser({
      ctx: fakeVerificationContext().ctx as never,
      context: bootstrapContext({ email: "eve@example.com" }),
    }),
  ).rejects.toMatchObject({ body: { code: "admin_email_mismatch" } });
  const fake = fakeVerificationContext();
  const afterVerification = options.registration?.afterVerification;
  if (!afterVerification) {
    throw new Error("missing afterVerification");
  }
  await expect(
    afterVerification({
      ctx: fake.ctx as never,
      context: bootstrapContext({ email: "eve@example.com" }),
      verification: { verified: true } as never,
      user: { id: "ignored", name: "Eve", displayName: "Eve" },
      clientData: { id: "cred" } as never,
    }),
  ).rejects.toMatchObject({ body: { code: "admin_email_mismatch" } });
  expect(fake.created).toHaveLength(0);
  expect(await userCount()).toBe(0);
});

test("bootstrap with the admin email is refused when the setup token is set but missing", async () => {
  const options = consolePasskeyOptions({
    DB: db,
    NOITE_ADMIN_EMAIL: ADMIN_EMAIL,
    CONSOLE_SETUP_TOKEN: SETUP_TOKEN,
  });
  const resolveUser = options.registration?.resolveUser;
  if (!resolveUser) {
    throw new Error("missing resolveUser");
  }
  const missing = JSON.stringify({ mode: "bootstrap", email: ADMIN_EMAIL, name: "Ada" });
  await expect(
    resolveUser({
      ctx: fakeVerificationContext().ctx as never,
      context: missing,
    }),
  ).rejects.toMatchObject({ body: { code: "invalid_setup_token" } });
  await expect(
    resolveUser({
      ctx: fakeVerificationContext().ctx as never,
      context: bootstrapContext({ setupToken: "wrong-token" }),
    }),
  ).rejects.toMatchObject({ body: { code: "invalid_setup_token" } });
  expect(await userCount()).toBe(0);
});

test("bootstrap creates the admin account once; the optional token allows email-only setup", async () => {
  const first = await runAfterVerification(bootstrapContext());
  expect(first.result?.userId).toBeDefined();
  expect(first.created).toEqual([expect.objectContaining({ email: ADMIN_EMAIL, role: "admin" })]);
  expect(await userCount()).toBe(1);
  const claim = await db
    .prepare("SELECT value FROM console_meta WHERE key = 'bootstrap_owner'")
    .first<{ value: string }>();
  expect(claim?.value).toBe(ADMIN_EMAIL);

  // Further bootstrap attempts (even admin + token) are refused.
  await expect(runAfterVerification(bootstrapContext({ name: "Eve" }))).rejects.toMatchObject({
    body: { code: "setup_closed" },
  });
  expect(await userCount()).toBe(1);

  // With CONSOLE_SETUP_TOKEN unset, the admin email alone gates setup.
  await t.reset();
  const options = consolePasskeyOptions({ DB: db, NOITE_ADMIN_EMAIL: ADMIN_EMAIL });
  const afterVerification = options.registration?.afterVerification;
  if (!afterVerification) {
    throw new Error("missing afterVerification");
  }
  const fake = fakeVerificationContext();
  const result = await afterVerification({
    ctx: fake.ctx as never,
    context: bootstrapContext({ setupToken: "" }),
    verification: { verified: true } as never,
    user: { id: "ignored", name: "Ada", displayName: "Ada" },
    clientData: { id: "cred" } as never,
  });
  expect(result?.userId).toBeDefined();
  expect(fake.created[0]?.role).toBe("admin");
});

test("invitation signup is accepted once and refused after acceptance", async () => {
  await bootstrapAdmin();
  const created = await createInvitation(db, {
    email: "member@example.com",
    role: "admin",
    invitedByUserId: "admin-1",
  });
  const options = consolePasskeyOptions({
    DB: db,
    NOITE_ADMIN_EMAIL: ADMIN_EMAIL,
    CONSOLE_SETUP_TOKEN: SETUP_TOKEN,
  });
  const resolveUser = options.registration?.resolveUser;
  if (!resolveUser) {
    throw new Error("missing resolveUser");
  }
  await expect(
    resolveUser({
      ctx: fakeVerificationContext().ctx as never,
      context: signupContext("member@example.com", created.token),
    }),
  ).resolves.toMatchObject({ name: "member@example.com" });

  const accepted = await runAfterVerification(signupContext("member@example.com", created.token));
  expect(accepted.created).toEqual([
    expect.objectContaining({ email: "member@example.com", role: "admin" }),
  ]);
  const invitation = await db
    .prepare("SELECT accepted_at FROM console_invitation WHERE id = ?")
    .bind(created.invitation.id)
    .first<{ accepted_at: number | null }>();
  expect(invitation?.accepted_at).not.toBeNull();

  // Same token/email again is refused and creates no user.
  await expect(
    runAfterVerification(signupContext("member@example.com", created.token)),
  ).rejects.toMatchObject({ body: { code: "invalid_invitation" } });
  expect(await userCount()).toBe(2);
});

test("invitation signup is refused for a mismatched email or expired invitation", async () => {
  await bootstrapAdmin();
  const live = await createInvitation(db, {
    email: "member@example.com",
    role: "member",
    invitedByUserId: "admin-1",
  });
  await expect(
    runAfterVerification(signupContext("other@example.com", live.token)),
  ).rejects.toMatchObject({ body: { code: "invalid_invitation" } });

  const expired = await createInvitation(db, {
    email: "late@example.com",
    role: "member",
    invitedByUserId: "admin-1",
    now: Date.now() - 8 * 24 * 60 * 60 * 1000,
  });
  await expect(
    runAfterVerification(signupContext("late@example.com", expired.token)),
  ).rejects.toMatchObject({ body: { code: "invalid_invitation" } });
  expect(await userCount()).toBe(1);
});

test("the invitation token is stored only as a SHA-256 hash", async () => {
  const created = await createInvitation(db, {
    email: "member@example.com",
    role: "member",
    invitedByUserId: "admin-1",
  });
  const row = await db
    .prepare("SELECT * FROM console_invitation WHERE id = ?")
    .bind(created.invitation.id)
    .first<Record<string, unknown>>();
  expect(row?.token_hash).toBe(await hashInvitationToken(created.token));
  expect(row?.token_hash).not.toBe(created.token);
  expect(created.token.length).toBeGreaterThanOrEqual(32);
  for (const value of Object.values(row ?? {})) {
    expect(value).not.toBe(created.token);
  }
});

test("open registration is off by default and allows member signup only when enabled", async () => {
  await bootstrapAdmin();
  expect(await isOpenRegistrationEnabled(db)).toBe(false);
  await expect(runAfterVerification(signupContext("new@example.com"))).rejects.toMatchObject({
    body: { code: "signup_closed" },
  });
  expect(await userCount()).toBe(1);

  await setOpenRegistrationEnabled(db, true);
  expect(await isOpenRegistrationEnabled(db)).toBe(true);
  const signedUp = await runAfterVerification(signupContext("new@example.com"));
  expect(signedUp.created).toEqual([
    expect.objectContaining({ email: "new@example.com", role: "member" }),
  ]);

  await setOpenRegistrationEnabled(db, false);
  await expect(runAfterVerification(signupContext("later@example.com"))).rejects.toMatchObject({
    body: { code: "signup_closed" },
  });
  expect(await userCount()).toBe(2);
});

test("atomic slot claim allows exactly one winner and token validation reads the D1 slot", async () => {
  const outcomes = await Promise.all([
    claimBootstrapSlot(db, "a@example.com"),
    claimBootstrapSlot(db, "b@example.com"),
  ]);
  expect(outcomes.filter(Boolean)).toHaveLength(1);
  const adminContext = parseRegistrationContext(bootstrapContext());
  await expect(
    checkBootstrapAllowed(
      db,
      { NOITE_ADMIN_EMAIL: ADMIN_EMAIL, CONSOLE_SETUP_TOKEN: SETUP_TOKEN },
      adminContext,
    ),
  ).rejects.toMatchObject({ code: "setup_closed" });
});

test("the auth config disables password auth, adds the role field, and sets session/cookie policy", async () => {
  const configFn = authConfig as unknown as (ctx: {
    defaults: Record<string, unknown>;
    env: Record<string, unknown>;
    request: Request;
    dialect: "sqlite";
  }) => Record<string, unknown>;
  const httpsConfig = configFn({
    defaults: { plugins: [] },
    env: { DB: db, NOITE_ADMIN_EMAIL: ADMIN_EMAIL, CONSOLE_SETUP_TOKEN: SETUP_TOKEN },
    request: new Request("https://app.noite.now/login"),
    dialect: "sqlite",
  });
  expect(httpsConfig["emailAndPassword"]).toEqual({ enabled: false });
  expect(httpsConfig["user"]).toMatchObject({
    additionalFields: {
      role: { type: "string", defaultValue: "member", input: false },
    },
  });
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
    env: { DB: db, NOITE_ADMIN_EMAIL: ADMIN_EMAIL, CONSOLE_SETUP_TOKEN: SETUP_TOKEN },
    request: new Request("http://localhost:5173/login"),
    dialect: "sqlite",
  });
  expect(httpConfig["advanced"]).toMatchObject({ useSecureCookies: false });
});
