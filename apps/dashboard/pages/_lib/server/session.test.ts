import { afterAll, beforeAll, beforeEach, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import { ConsoleError } from "./errors.ts";
import {
  clearSessionCookie,
  CONSOLE_SESSION_COOKIE,
  createConsoleSession,
  deleteSessionByToken,
  FRESH_AUTH_WINDOW_MS,
  FRESH_AUTH_FUTURE_SKEW_MS,
  hashSessionToken,
  loadConsoleSession,
  markSessionFresh,
  requireFreshAuth,
  requireFreshAuthAny,
  sessionCookie,
  SESSION_ABSOLUTE_MAX_MS,
  SESSION_SLIDING_MS,
  setConsoleSession,
  type ConsoleSessionInfo,
} from "./session.ts";
import { insertConsoleUser } from "./store.ts";

const NOW = 1_800_000_000_000;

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

async function seedUser(): Promise<void> {
  await insertConsoleUser(db, {
    id: "user-1",
    display_name: "Ada",
    email: "ada@example.com",
    created_at: NOW,
    last_seen_at: NOW,
  });
}

async function sessionRow(
  id: string,
): Promise<{ last_seen_at: number; expires_at: number; fresh_auth_at: number } | null> {
  return db
    .prepare("SELECT last_seen_at, expires_at, fresh_auth_at FROM console_session WHERE id = ?")
    .bind(id)
    .first<{ last_seen_at: number; expires_at: number; fresh_auth_at: number }>();
}

test("session cookie is a __Host cookie with HttpOnly/Secure/Lax/Path=/ and stores only the hash", async () => {
  await seedUser();
  const created = await createConsoleSession(db, "user-1", NOW);
  expect(sessionCookie(created.token)).toBe(
    `${CONSOLE_SESSION_COOKIE}=${created.token}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=${SESSION_SLIDING_MS / 1000}`,
  );
  expect(clearSessionCookie()).toContain(`${CONSOLE_SESSION_COOKIE}=;`);
  expect(clearSessionCookie()).toContain("Max-Age=0");
  const stored = await db
    .prepare("SELECT token_hash FROM console_session WHERE id = ?")
    .bind(created.info.session.id)
    .first<{ token_hash: string }>();
  expect(stored?.token_hash).toBe(await hashSessionToken(created.token));
  expect(stored?.token_hash).not.toContain(created.token);
  const loaded = await loadConsoleSession(db, created.token, NOW);
  expect(loaded?.info.user).toEqual({ id: "user-1", name: "Ada", email: "ada@example.com" });
  expect(loaded?.info.session.freshAuthAt).toBe(new Date(NOW).toISOString());
  expect(loaded?.info.session.freshAuthInstanceId).toBeNull();
});

test("markSessionFresh binds fresh auth to the instance and createConsoleSession stores it", async () => {
  await seedUser();
  const created = await createConsoleSession(db, "user-1", NOW, {
    freshAuthInstanceId: "inst-a",
  });
  expect(created.info.session.freshAuthInstanceId).toBe("inst-a");
  const loaded = await loadConsoleSession(db, created.token, NOW);
  expect(loaded?.info.session.freshAuthInstanceId).toBe("inst-a");
  await markSessionFresh(db, created.info.session.id, "user-1", NOW + 1000, "inst-b");
  const row = await db
    .prepare("SELECT fresh_auth_at, fresh_auth_instance_id FROM console_session WHERE id = ?")
    .bind(created.info.session.id)
    .first<{ fresh_auth_at: number; fresh_auth_instance_id: string }>();
  expect(row).toEqual({ fresh_auth_at: NOW + 1000, fresh_auth_instance_id: "inst-b" });
});

test("sliding expiry refreshes at most once an hour and extends seven days", async () => {
  await seedUser();
  const created = await createConsoleSession(db, "user-1", NOW);
  const id = created.info.session.id;
  const initial = await sessionRow(id);
  expect(initial?.expires_at).toBe(NOW + SESSION_SLIDING_MS);

  const early = await loadConsoleSession(db, created.token, NOW + 30 * 60_000);
  expect(early?.refreshed).toBe(false);
  expect(await sessionRow(id)).toEqual(initial);

  const touchedAt = NOW + 61 * 60_000;
  const later = await loadConsoleSession(db, created.token, touchedAt);
  expect(later?.refreshed).toBe(true);
  const afterTouch = await sessionRow(id);
  expect(afterTouch?.last_seen_at).toBe(touchedAt);
  expect(afterTouch?.expires_at).toBe(touchedAt + SESSION_SLIDING_MS);
  expect(later?.info.session.expiresAt).toBe(new Date(afterTouch?.expires_at ?? 0).toISOString());
});

test("an inactive session expires after seven days and is deleted", async () => {
  await seedUser();
  const created = await createConsoleSession(db, "user-1", NOW);
  const expired = await loadConsoleSession(db, created.token, NOW + SESSION_SLIDING_MS + 1);
  expect(expired).toBeNull();
  const count = await db
    .prepare("SELECT COUNT(*) AS count FROM console_session WHERE id = ?")
    .bind(created.info.session.id)
    .first<{ count: number }>();
  expect(Number(count?.count)).toBe(0);
});

test("the thirty-day absolute cap ends a continuously refreshed session", async () => {
  await seedUser();
  const created = await createConsoleSession(db, "user-1", NOW);
  const id = created.info.session.id;
  for (let day = 1; day <= 29; day++) {
    const active = await loadConsoleSession(db, created.token, NOW + day * 24 * 60 * 60 * 1000);
    expect(active).not.toBeNull();
  }
  const nearCap = NOW + SESSION_ABSOLUTE_MAX_MS - 60_000;
  const loaded = await loadConsoleSession(db, created.token, nearCap);
  expect(loaded).not.toBeNull();
  const row = await sessionRow(id);
  expect(row?.expires_at).toBe(NOW + SESSION_ABSOLUTE_MAX_MS);
  expect(row?.last_seen_at).toBe(nearCap);

  const past = await loadConsoleSession(db, created.token, NOW + SESSION_ABSOLUTE_MAX_MS);
  expect(past).toBeNull();
  const count = await db
    .prepare("SELECT COUNT(*) AS count FROM console_session WHERE id = ?")
    .bind(id)
    .first<{ count: number }>();
  expect(Number(count?.count)).toBe(0);
});

test("deleting by token removes the session row", async () => {
  await seedUser();
  const created = await createConsoleSession(db, "user-1", NOW);
  await deleteSessionByToken(db, created.token);
  expect(await loadConsoleSession(db, created.token, NOW)).toBeNull();
});

function infoAt(
  freshAuthAt: number,
  freshAuthInstanceId: string | null = "inst-1",
): ConsoleSessionInfo {
  return {
    user: { id: "user-1", name: "Ada", email: "ada@example.com" },
    session: {
      id: "s1",
      createdAt: new Date(NOW).toISOString(),
      expiresAt: new Date(NOW + SESSION_SLIDING_MS).toISOString(),
      freshAuthAt: new Date(freshAuthAt).toISOString(),
      freshAuthInstanceId,
    },
  };
}

test("requireFreshAuth accepts a fresh passkey assertion on the target instance only", async () => {
  const now = Date.now();
  await t.run(() => {
    setConsoleSession(infoAt(now - 60_000));
    expect(requireFreshAuth("inst-1").user.id).toBe("user-1");
    expect(() => requireFreshAuth("inst-2")).toThrow(
      expect.objectContaining({ code: "fresh_auth_required" }),
    );
    expect(requireFreshAuthAny(["inst-1", "inst-2"]).user.id).toBe("user-1");
    expect(() => requireFreshAuthAny(["inst-2"])).toThrow(
      expect.objectContaining({ code: "fresh_auth_required" }),
    );
  });
  await t.run(() => {
    setConsoleSession(infoAt(now - 60_000, null));
    expect(() => requireFreshAuth("inst-1")).toThrow(
      expect.objectContaining({ code: "fresh_auth_required" }),
    );
  });
});

test("requireFreshAuth refuses stale and far-future fresh_auth_at values", async () => {
  const now = Date.now();
  await t.run(() => {
    setConsoleSession(infoAt(now - FRESH_AUTH_WINDOW_MS));
    let caught: unknown;
    try {
      requireFreshAuth("inst-1");
    } catch (error) {
      caught = error;
    }
    expect(caught).toBeInstanceOf(ConsoleError);
    if (caught instanceof ConsoleError) {
      expect(caught.status).toBe(403);
      expect(caught.code).toBe("fresh_auth_required");
    }
  });
  await t.run(() => {
    setConsoleSession(infoAt(Date.now() + FRESH_AUTH_FUTURE_SKEW_MS + 10_000));
    expect(() => requireFreshAuth("inst-1")).toThrow(
      expect.objectContaining({ code: "fresh_auth_required" }),
    );
  });
  await t.run(() => {
    setConsoleSession(infoAt(Date.now() + 30_000));
    expect(requireFreshAuth("inst-1").user.id).toBe("user-1");
  });
  await t.run(() => {
    setConsoleSession(null);
    let caught: unknown;
    try {
      requireFreshAuth("inst-1");
    } catch (error) {
      caught = error;
    }
    expect(caught).toBeInstanceOf(ConsoleError);
    if (caught instanceof ConsoleError) {
      expect(caught.status).toBe(401);
      expect(caught.code).toBe("unauthenticated");
    }
  });
});
