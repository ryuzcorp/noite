/* oxlint-disable eslint/require-await, anti-slop/no-unknown-returns, anti-slop/no-known-value-widening, anti-slop/no-chained-type-assertions, anti-slop/require-safety-comment-for-type-assertion -- test doubles: a fake session, runner fetch and env stand in for the platform */
import {
  afterAll,
  afterEach,
  beforeAll,
  beforeEach,
  describe,
  expect,
  mock,
  spyOn,
  test,
} from "bun:test";

import { grantCollaborator } from "../../lib/collaborators";
import { controlEnv, stampControlEnv } from "../../lib/control-env";
import { ensureDb, setD1Binding } from "../../lib/db";
import * as sessionServer from "../../lib/server/session.server";
import type { TestD1 } from "../../testing/d1";
import { createTestD1 } from "../../testing/d1";
import { handleEnvAuth } from "./env-auth";

/** The signed-in account the route sees; null = signed out. */
let sessionUser: { email: string; id: string; name: string } | null = null;

// The route reads its session through session.server; replace that one read
// (nothing else in that module is used here) so the test can drive both the
// signed-out and signed-in paths without minting a real better-auth session.
// A per-test spy, restored below: `mock.module` is process-wide, so a
// file-level double leaked into every later file in a shared-process run.

const ENV = {
  BASE_DOMAIN: "noite.localhost",
  BETTER_AUTH_SECRET: "env-auth-test-secret-0123456789abcdef",
  BETTER_AUTH_URL: "http://noite.localhost:9080",
  RUNNER_TOKEN: "runner-secret",
  RUNNER_URL: "http://runner.test",
};

const APP = { id: "app-1", slug: "app-one" };

const ENVIRONMENT = {
  appId: "app-1",
  appSlug: "app-one",
  gitRef: "refs/heads/feat-x",
  id: "env-1",
  label: "feat-x",
};

let db: TestD1;

interface RunnerCall {
  method: string;
  params: Record<string, string>;
  path: string;
}

let calls: RunnerCall[] = [];

const APP_ROUTE = /^\/v1\/apps\/(?<id>[^/]+)$/u;

const ENVIRONMENTS_ROUTE = /^\/v1\/apps\/(?<id>[^/]+)\/environments$/u;

const GRANT_ROUTE =
  /^\/v1\/apps\/(?<id>[^/]+)\/environments\/(?<env>[^/]+)\/grant$/u;

const SHADOW_ROUTE = /^\/v1\/preview-host-shadowed$/u;

/** The shadow check's answer for the next call: `false` clears the flat
 * host (existing tests keep their flat redirect), `true` shadows it, and
 * `"fail"` drops the call so the route fails closed to the legacy host. */
let shadowAnswer: boolean | "fail" = false;

const answer = (method: string, path: string): unknown => {
  if (method === "GET" && APP_ROUTE.test(path)) {
    return APP;
  }

  if (method === "GET" && ENVIRONMENTS_ROUTE.test(path)) {
    return [ENVIRONMENT];
  }

  if (method === "GET" && SHADOW_ROUTE.test(path)) {
    return shadowAnswer === "fail" ? null : { shadowed: shadowAnswer };
  }

  if (method === "POST" && GRANT_ROUTE.test(path)) {
    return { token: "tok" };
  }

  return null;
};

const realFetch = globalThis.fetch;
const savedRunnerToken = controlEnv.RUNNER_TOKEN;
const savedRunnerUrl = controlEnv.RUNNER_URL;

beforeAll(async () => {
  db = createTestD1();
  setD1Binding(db.d1);
  await ensureDb();
  controlEnv.RUNNER_TOKEN = ENV.RUNNER_TOKEN;
  controlEnv.RUNNER_URL = ENV.RUNNER_URL;
  stampControlEnv(ENV as KitEnv);
  // SAFETY: the double only has to satisfy the REST call shape runnerFetch makes.
  globalThis.fetch = (async (
    input: string | URL | Request,
    init?: RequestInit
  ) => {
    const url = new URL(String(input));
    const method = (init?.method ?? "GET").toUpperCase();

    // SAFETY: runnerFetch sends a JSON string body on every mutating call and
    // the route reads it back as a flat object (test double only).
    // oxlint-disable-next-line anti-slop/no-runtime-typeof -- the body is a plain JSON string on every runner call; there is no other representation to consider.
    const body: Record<string, string> | undefined =
      // oxlint-disable-next-line anti-slop/no-runtime-typeof -- same reason as above.
      typeof init?.body === "string"
        ? (JSON.parse(init.body) as Record<string, string>)
        : undefined;

    calls.push({
      method,
      params: body ?? Object.fromEntries(url.searchParams.entries()),
      path: url.pathname,
    });
    const result = answer(method, url.pathname);

    return result === null
      ? new Response("not found", { status: 404 })
      : Response.json(result);
  }) as unknown as typeof fetch;
});

afterAll(() => {
  globalThis.fetch = realFetch;

  if (savedRunnerToken === undefined) {
    Reflect.deleteProperty(controlEnv, "RUNNER_TOKEN");
  } else {
    controlEnv.RUNNER_TOKEN = savedRunnerToken;
  }

  if (savedRunnerUrl === undefined) {
    Reflect.deleteProperty(controlEnv, "RUNNER_URL");
  } else {
    controlEnv.RUNNER_URL = savedRunnerUrl;
  }
});

beforeEach(() => {
  spyOn(sessionServer, "getSessionOrNull").mockImplementation(async () =>
    sessionUser ? { impersonatedBy: null, user: sessionUser } : null
  );
  calls = [];
  sessionUser = null;
  shadowAnswer = false;
  db.raw.run(`DELETE FROM app_collaborator`);
  db.raw.run(`DELETE FROM "user"`);
  db.raw.run(`INSERT INTO "user" (id, name, email) VALUES (?, ?, ?)`, [
    "u-view",
    "View",
    "view@example.com",
  ]);
  db.raw.run(`INSERT INTO "user" (id, name, email) VALUES (?, ?, ?)`, [
    "u-stranger",
    "Stranger",
    "stranger@example.com",
  ]);
});

afterEach(() => {
  sessionUser = null;
  mock.restore();
});

const signIn = (id: string) => {
  sessionUser = { email: `${id}@example.com`, id, name: id };
};

const call = async (
  query: string,
  headers: Record<string, string> = {}
): Promise<Response> => {
  const request = new Request(`http://127.0.0.1:8090/api/env-auth${query}`, {
    headers,
  });

  const response = await handleEnvAuth(request, ENV as never, {});

  if (!response) {
    throw new Error("route answered nothing");
  }

  return response;
};

const returnUrl = (host = "feat-x.app-one.noite.localhost:9080") =>
  encodeURIComponent(`http://${host}/files/a.ts?line=3`);

describe("GET /api/env-auth", () => {
  test("requires env and app", async () => {
    const missing = await call("");
    const noApp = await call("?env=env-1");
    const noEnv = await call("?app=app-1");
    expect(missing.status).toBe(400);
    expect(noApp.status).toBe(400);
    expect(noEnv.status).toBe(400);
  });

  test("sends a signed-out viewer to /login with this URL to come back to", async () => {
    const response = await call(`?env=env-1&app=app-1&return=${returnUrl()}`);
    expect(response.status).toBe(302);
    const location = response.headers.get("location") ?? "";
    expect(location.startsWith("/login?return=")).toBe(true);

    const back = new URLSearchParams(location.slice("?login".length)).get(
      "return"
    );

    expect(back).toBe(
      `/api/env-auth?env=env-1&app=app-1&return=${returnUrl()}`
    );
    // No runner call is made before the session exists.
    expect(calls).toEqual([]);
  });

  test("refuses a signed-in non-collaborator", async () => {
    signIn("u-stranger");
    const response = await call(`?env=env-1&app=app-1&return=${returnUrl()}`);
    expect(response.status).toBe(403);
    expect(calls.map((one) => one.path)).toEqual(["/v1/apps/app-1"]);
  });

  test("answers a frame with a page, never a bare line or the login form", async () => {
    // A preview frame's own navigation carries `Sec-Fetch-Dest: iframe`; the
    // login form is not an answer inside one, so the signed-out case is a page
    // whose sign-in link opens top-level.
    const signedOut = await call(`?env=env-1&app=app-1&return=${returnUrl()}`, {
      "sec-fetch-dest": "iframe",
    });

    expect(signedOut.status).toBe(401);
    expect(signedOut.headers.get("content-type")).toBe(
      "text/html; charset=utf-8"
    );
    const signInPage = await signedOut.text();
    expect(signInPage).toContain("Sign in to view this preview");
    expect(signInPage).toContain('target="_top"');
    expect(signInPage).toContain('href="/login?return=');
    // A refusal the gate cannot resolve reads as a page too.
    signIn("u-view");
    await grantCollaborator(APP.id, "u-view", "view");

    const missing = await call(`?env=other&app=app-1&return=${returnUrl()}`, {
      "sec-fetch-dest": "iframe",
    });

    expect(missing.status).toBe(404);
    expect(await missing.text()).toContain("expired or was deleted");
  });

  test("mints a grant and 302s to the environment's own /__noite/auth", async () => {
    signIn("u-view");
    await grantCollaborator(APP.id, "u-view", "view");

    const response = await call(`?env=env-1&app=app-1&return=${returnUrl()}`, {
      "x-forwarded-host": "noite.localhost:9080",
    });

    expect(response.status).toBe(302);
    expect(response.headers.get("location")).toBe(
      "http://feat-x.app-one.noite.localhost:9080/__noite/auth?token=tok&return=%2Ffiles%2Fa.ts%3Fline%3D3"
    );
    expect(calls.map((one) => one.path)).toEqual([
      "/v1/apps/app-1",
      "/v1/apps/app-1/environments",
      "/v1/preview-host-shadowed",
      "/v1/apps/app-1/environments/env-1/grant",
    ]);
    expect(
      calls.find((one) => one.path.endsWith("/environments"))?.params.role
    ).toBe("view");
    expect(
      calls.find((one) => one.path.endsWith("/grant"))?.params.userId
    ).toBe("u-view");
  });

  test("never trusts the host inside return", async () => {
    signIn("u-view");
    await grantCollaborator(APP.id, "u-view", "view");

    const response = await call(
      `?env=env-1&app=app-1&return=${returnUrl("evil.example")}`,
      { "x-forwarded-host": "noite.localhost:9080" }
    );

    expect(response.headers.get("location")).toBe(
      "http://feat-x.app-one.noite.localhost:9080/__noite/auth?token=tok&return=%2F"
    );
  });

  test("sends a flat-host visitor back to the flat host", async () => {
    signIn("u-view");
    await grantCollaborator(APP.id, "u-view", "view");

    // The runner hashes `app-1 + "\n" + refs/heads/feat-x` to 2624a5c0; a
    // visitor gated on the flat host must land back on it (Cloudflare
    // Universal SSL covers only the single-label host).
    const flat = "app-one-p-2624a5c0.noite.localhost:9080";
    const flatReturn = encodeURIComponent(`http://${flat}/files/a.ts?line=3`);

    const response = await call(`?env=env-1&app=app-1&return=${flatReturn}`, {
      "x-forwarded-host": "noite.localhost:9080",
    });

    expect(response.status).toBe(302);
    expect(response.headers.get("location")).toBe(
      `http://${flat}/__noite/auth?token=tok&return=%2Ffiles%2Fa.ts%3Fline%3D3`
    );
  });

  test("falls back to the legacy host when the flat host is shadowed", async () => {
    signIn("u-view");
    await grantCollaborator(APP.id, "u-view", "view");
    shadowAnswer = true;

    const flat = "app-one-p-2624a5c0.noite.localhost:9080";
    const flatReturn = encodeURIComponent(`http://${flat}/files/a.ts?line=3`);

    const response = await call(`?env=env-1&app=app-1&return=${flatReturn}`, {
      "x-forwarded-host": "noite.localhost:9080",
    });

    // The flat host belongs to a tenant, so the grant goes to the legacy
    // host the preview still owns — never to the tenant-owned flat host.
    // The `return` named the lost flat host, so its path is dropped too
    // (the selector only trusts a path on a host the preview still owns).
    expect(response.status).toBe(302);
    expect(response.headers.get("location")).toBe(
      "http://feat-x.app-one.noite.localhost:9080/__noite/auth?token=tok&return=%2F"
    );
  });

  test("fails closed to the legacy host when the shadow check fails", async () => {
    signIn("u-view");
    await grantCollaborator(APP.id, "u-view", "view");
    shadowAnswer = "fail";

    const flat = "app-one-p-2624a5c0.noite.localhost:9080";
    const flatReturn = encodeURIComponent(`http://${flat}/files/a.ts?line=3`);

    const response = await call(`?env=env-1&app=app-1&return=${flatReturn}`, {
      "x-forwarded-host": "noite.localhost:9080",
    });

    // The runner could not clear the flat host, so the route refuses to
    // bounce a grant there and keeps the legacy host instead (with the
    // same untrusted-host path drop as the shadowed case).
    expect(response.status).toBe(302);
    expect(response.headers.get("location")).toBe(
      "http://feat-x.app-one.noite.localhost:9080/__noite/auth?token=tok&return=%2F"
    );
  });

  test("404s an environment the app does not own", async () => {
    signIn("u-view");
    await grantCollaborator(APP.id, "u-view", "view");

    const response = await call(`?env=other&app=app-1&return=${returnUrl()}`, {
      "x-forwarded-host": "noite.localhost:9080",
    });

    expect(response.status).toBe(404);
  });
});
