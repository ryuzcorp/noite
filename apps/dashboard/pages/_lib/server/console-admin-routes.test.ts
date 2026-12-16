// Console admin routes: non-admin accounts are refused with 403 on every
// /api/console admin endpoint; admins can list accounts, create an invitation
// (link uses /signup?invite= and the DB stores only the token hash), revoke
// it, and flip open registration.

import { afterAll, beforeAll, beforeEach, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import { DELETE as deleteInvitation } from "../../../routes/api/console/invitations/[id].ts";
import { POST as createInvitationRoute } from "../../../routes/api/console/invitations/index.ts";
import { GET as listAccountsRoute } from "../../../routes/api/console/accounts.ts";
import { POST as openRegistrationRoute } from "../../../routes/api/console/open-registration.ts";
import { hashInvitationToken } from "./accounts.ts";

const ORIGIN = "https://app.noite.now";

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

function withCsrfHeaders(request: Request): Request {
  const headers = new Headers(request.headers);
  headers.set("origin", ORIGIN);
  headers.set("x-noite-console", "1");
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

function context(
  request: Request,
  params: Record<string, string> = {},
): {
  req: { raw: Request; param: (name: string) => string | undefined };
  env: Record<string, unknown>;
  json: (body: unknown, status?: number, headers?: Record<string, string>) => Response;
} {
  return {
    req: { raw: request, param: (name: string) => params[name] },
    env: t.env,
    json: (body, status = 200, headers = {}) =>
      Response.json(body, {
        status,
        headers: { "content-type": "application/json", ...headers },
      }),
  };
}

function sessionFor(role: "admin" | "member"): never {
  return {
    user: { id: `user-${role}`, email: `${role}@example.com`, name: role, role },
    session: {
      id: "s1",
      token: "t1",
      createdAt: new Date().toISOString(),
      expiresAt: new Date(Date.now() + 86_400_000).toISOString(),
    },
  } as never;
}

async function seedAdmin(): Promise<void> {
  await db
    .prepare(
      "INSERT INTO user (id, name, email, emailVerified, role, createdAt, updatedAt) VALUES (?, ?, ?, 1, 'admin', ?, ?)",
    )
    .bind("user-admin", "Admin", "admin@example.com", Date.now(), Date.now())
    .run();
}

test("a non-admin cannot call any console admin route", async () => {
  const getRequest = new Request(`${ORIGIN}/api/console/accounts`, { method: "GET" });
  const postInvite = withCsrfHeaders(
    new Request(`${ORIGIN}/api/console/invitations`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ email: "new@example.com", role: "member" }),
    }),
  );
  const deleteInvite = withCsrfHeaders(
    new Request(`${ORIGIN}/api/console/invitations/inv-1`, { method: "DELETE" }),
  );
  const postRegistration = withCsrfHeaders(
    new Request(`${ORIGIN}/api/console/open-registration`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ enabled: true }),
    }),
  );
  const responses = await Promise.all([
    t.run(() => listAccountsRoute(context(getRequest) as never), { session: sessionFor("member") }),
    t.run(() => createInvitationRoute(context(postInvite) as never), {
      session: sessionFor("member"),
    }),
    t.run(() => deleteInvitation(context(deleteInvite, { id: "inv-1" }) as never), {
      session: sessionFor("member"),
    }),
    t.run(() => openRegistrationRoute(context(postRegistration) as never), {
      session: sessionFor("member"),
    }),
  ]);
  for (const response of responses) {
    expect(response).toBeInstanceOf(Response);
    if (response instanceof Response) {
      expect(response.status).toBe(403);
      expect(await response.json()).toMatchObject({ code: "admin_required" });
    }
  }
});

test("an admin creates, lists, and revokes an invitation; the link carries the one-time token", async () => {
  await seedAdmin();
  const admin = sessionFor("admin");
  const inviteResponse = await t.run(
    () =>
      createInvitationRoute(
        context(
          withCsrfHeaders(
            new Request(`${ORIGIN}/api/console/invitations`, {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ email: "Member@Example.com", role: "member" }),
            }),
          ),
        ) as never,
      ),
    { session: admin },
  );
  expect(inviteResponse).toBeInstanceOf(Response);
  if (!(inviteResponse instanceof Response)) {
    return;
  }
  expect(inviteResponse.status).toBe(201);
  const created = (await inviteResponse.json()) as {
    invitation: { id: string; email: string; role: string };
    inviteUrl: string;
  };
  expect(created.invitation).toMatchObject({
    email: "member@example.com",
    role: "member",
  });
  expect(created.inviteUrl.startsWith("/signup?invite=")).toBe(true);
  const token = decodeURIComponent(created.inviteUrl.slice("/signup?invite=".length));
  const stored = await db
    .prepare("SELECT token_hash FROM console_invitation WHERE id = ?")
    .bind(created.invitation.id)
    .first<{ token_hash: string }>();
  expect(stored?.token_hash).toBe(await hashInvitationToken(token));
  expect(stored?.token_hash).not.toBe(token);

  const listResponse = await t.run(
    () =>
      listAccountsRoute(
        context(new Request(`${ORIGIN}/api/console/accounts`, { method: "GET" })) as never,
      ),
    { session: admin },
  );
  expect(listResponse).toBeInstanceOf(Response);
  if (!(listResponse instanceof Response)) {
    return;
  }
  const overview = (await listResponse.json()) as {
    accounts: Array<{ id: string; role: string }>;
    invitations: Array<{ id: string; email: string }>;
    openRegistration: boolean;
  };
  expect(overview.accounts).toEqual(
    expect.arrayContaining([expect.objectContaining({ id: "user-admin", role: "admin" })]),
  );
  expect(overview.invitations).toEqual([
    expect.objectContaining({ id: created.invitation.id, email: "member@example.com" }),
  ]);
  expect(overview.openRegistration).toBe(false);

  const openResponse = await t.run(
    () =>
      openRegistrationRoute(
        context(
          withCsrfHeaders(
            new Request(`${ORIGIN}/api/console/open-registration`, {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ enabled: true }),
            }),
          ),
        ) as never,
      ),
    { session: admin },
  );
  expect(openResponse).toBeInstanceOf(Response);
  if (openResponse instanceof Response) {
    expect(openResponse.status).toBe(200);
    expect(await openResponse.json()).toEqual({ openRegistration: true });
  }

  const revokeResponse = await t.run(
    () =>
      deleteInvitation(
        context(
          withCsrfHeaders(
            new Request(`${ORIGIN}/api/console/invitations/${created.invitation.id}`, {
              method: "DELETE",
            }),
          ),
          { id: created.invitation.id },
        ) as never,
      ),
    { session: admin },
  );
  expect(revokeResponse).toBeInstanceOf(Response);
  if (revokeResponse instanceof Response) {
    expect(revokeResponse.status).toBe(200);
  }
  const remaining = await db
    .prepare("SELECT COUNT(*) AS count FROM console_invitation WHERE id = ?")
    .bind(created.invitation.id)
    .first<{ count: number }>();
  expect(Number(remaining?.count ?? -1)).toBe(0);
});
