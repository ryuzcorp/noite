import { afterAll, beforeAll, beforeEach, expect, test } from "vite-plus/test";
import { createTestEnv, type TestEnv } from "void/testing";

import authMiddleware from "../../../middleware/03.auth.ts";
import { createConsoleSession } from "./session.ts";
import { insertConsoleUser } from "./store.ts";

const NOW = Date.now();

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

test("a response that resolved a console session is marked no-store", async () => {
  await insertConsoleUser(db, {
    id: "user-1",
    display_name: "Ada",
    email: "ada@example.com",
    created_at: NOW,
    last_seen_at: NOW,
  });
  const created = await createConsoleSession(db, "user-1", NOW);
  const request = {
    url: "https://app.noite.now/api/me",
    method: "GET",
    headers: {
      get(name: string) {
        return name.toLowerCase() === "cookie" ? `__Host-noite_console=${created.token}` : null;
      },
    },
  };
  const response = new Response('{"ok":true}', {
    headers: { "content-type": "application/json", "cache-control": "public, max-age=600" },
  });
  const values = new Map<string, unknown>();
  const context = {
    req: { url: request.url, raw: request, method: "GET" },
    env: { DB: db },
    res: response,
    set(key: string, value: unknown) {
      values.set(key, value);
    },
  };
  await t.run(async () => {
    await authMiddleware(context as never, async () => {});
  });
  expect(response.headers.get("cache-control")).toBe("no-store");
});

test("a response without a resolved console session keeps its cache headers", async () => {
  const request = {
    url: "https://app.noite.now/api/me",
    method: "GET",
    headers: { get: () => null },
  };
  const response = new Response('{"ok":true}', {
    headers: { "content-type": "application/json", "cache-control": "public, max-age=600" },
  });
  const context = {
    req: { url: request.url, raw: request, method: "GET" },
    env: { DB: db },
    res: response,
    set() {},
  };
  await t.run(async () => {
    await authMiddleware(context as never, async () => {});
  });
  expect(response.headers.get("cache-control")).toBe("public, max-age=600");
});
