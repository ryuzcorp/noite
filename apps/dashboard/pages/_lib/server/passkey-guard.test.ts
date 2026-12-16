// Last-passkey guard: POST /api/auth/passkey/delete-passkey deletes
// atomically only while another passkey remains, so two concurrent deletes
// can never leave the account with zero passkeys.

import { afterAll, beforeAll, beforeEach, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import passkeyGuard from "../../../middleware/04.passkey-guard.ts";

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

function deleteRequest(id: string): Request {
  return new Request("https://app.noite.now/api/auth/passkey/delete-passkey", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ id }),
  });
}

function context(request: Request): never {
  return {
    req: { raw: request, method: request.method, url: request.url },
    env: t.env,
  } as never;
}

function sessionCreated(ageMs: number): never {
  const createdAt = new Date(Date.now() - ageMs);
  return {
    user: { id: "user-1", email: "ada@example.com", name: "Ada" },
    session: {
      id: "s1",
      token: "t1",
      createdAt: createdAt.toISOString(),
      expiresAt: new Date(Date.now() + 86_400_000).toISOString(),
    },
  } as never;
}

const sessionState = sessionCreated(60_000);

async function runGuard(request: Request, session: never = sessionState): Promise<Response> {
  const response = await t.run(() => passkeyGuard(context(request), async () => {}), {
    session,
  });
  if (!(response instanceof Response)) {
    throw new Error("passkey guard returned no response");
  }
  return response;
}

async function seedUserAndPasskeys(ids: readonly string[]): Promise<void> {
  await db
    .prepare(
      "INSERT INTO user (id, name, email, emailVerified, createdAt, updatedAt) VALUES (?, ?, ?, 1, 0, 0)",
    )
    .bind("user-1", "Ada", "ada@example.com")
    .run();
  for (const id of ids) {
    await db
      .prepare(
        `INSERT INTO passkey (id, name, publicKey, userId, credentialID, counter, deviceType, backedUp, createdAt)
         VALUES (?, ?, ?, ?, ?, 0, 'singleDevice', 0, 0)`,
      )
      .bind(id, id, `pk-${id}`, "user-1", `cred-${id}`)
      .run();
  }
}

async function passkeyCount(): Promise<number> {
  const row = await db.prepare("SELECT COUNT(*) AS count FROM passkey").first<{ count: number }>();
  return Number(row?.count ?? 0);
}

test("deletes a passkey when another remains and never calls next()", async () => {
  await seedUserAndPasskeys(["pk-1", "pk-2"]);
  let nextCalled = false;
  const response = await t.run(
    () =>
      passkeyGuard(context(deleteRequest("pk-1")), async () => {
        nextCalled = true;
      }),
    { session: sessionState },
  );
  if (!(response instanceof Response)) {
    throw new Error("passkey guard returned no response");
  }
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ status: true });
  expect(nextCalled).toBe(false);
  expect(await passkeyCount()).toBe(1);
});

test("a session past the 30-day cap cannot delete a passkey", async () => {
  await seedUserAndPasskeys(["pk-1", "pk-2"]);
  const response = await runGuard(deleteRequest("pk-1"), sessionCreated(31 * 86_400_000));
  expect(response.status).toBe(401);
  const left = await db.prepare("SELECT COUNT(*) AS n FROM passkey").first<{ n: number }>();
  expect(left?.n).toBe(2);
});

test("a session older than five minutes must step up before deleting a passkey", async () => {
  await seedUserAndPasskeys(["pk-1", "pk-2"]);
  const response = await runGuard(deleteRequest("pk-1"), sessionCreated(10 * 60_000));
  expect(response.status).toBe(403);
});

test("refuses to delete the last passkey with 409 last_passkey", async () => {
  await seedUserAndPasskeys(["pk-1"]);
  const response = await runGuard(deleteRequest("pk-1"));
  expect(response.status).toBe(409);
  expect(await response.json()).toMatchObject({ code: "last_passkey" });
  expect(await passkeyCount()).toBe(1);
});

test("two concurrent deletes leave one passkey and one 409", async () => {
  await seedUserAndPasskeys(["pk-1", "pk-2"]);
  const responses = await Promise.all([
    runGuard(deleteRequest("pk-1")),
    runGuard(deleteRequest("pk-2")),
  ]);
  expect(responses.map((response) => response.status).sort()).toEqual([200, 409]);
  expect(await passkeyCount()).toBe(1);
});
