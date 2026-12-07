// Transport proof against a stubbed fetch: the bearer travels in exactly
// one place (the `Authorization` header), redirects fail closed, cookies
// stay out, and both runner error shapes map to `RunnerError`. This is the
// fetch-layer verification that stands in for a live runner until the
// Farol dev path (`make dev` + `NOITE_DASHBOARD_ORIGINS`) is up.

import { afterEach, expect, test } from "bun:test";

import { listProjects, RunnerError } from "./runner.ts";
import { clearSession, getSession, setSession } from "./session.ts";

const realFetch = globalThis.fetch;

interface Seen {
  url: string;
  init: RequestInit;
}

let seen: Seen[] = [];
let nextStatus = 200;
let nextBody: unknown = { projects: [] };

const stubFetch = async (url: string | URL | Request, init?: RequestInit): Promise<Response> => {
  seen.push({ init: init ?? {}, url: String(url) });
  return new Response(JSON.stringify(nextBody), {
    headers: { "content-type": "application/json" },
    status: nextStatus,
  });
};

afterEach(() => {
  globalThis.fetch = realFetch;
  clearSession();
  seen = [];
  nextStatus = 200;
  nextBody = { projects: [] };
});

const pair = (): void => {
  setSession(
    {
      expiresAt: null,
      grantId: "grant-1",
      principalId: "agent",
      runnerUrl: "https://runner.example",
      scope: "project:read",
      scopes: ["project:read"],
    },
    "secret-grant",
  );
};

test("the bearer travels in the Authorization header only", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  await listProjects("https://runner.example");
  expect(seen.length).toBe(1);
  const init = seen[0]?.init ?? {};
  const headers = new Headers(init.headers);
  expect(headers.get("authorization")).toBe("Bearer secret-grant");
  expect(init.redirect).toBe("error");
  expect(init.credentials).toBe("omit");
  // The bearer never leaks into the URL or the body.
  expect(seen[0]?.url).not.toContain("secret-grant");
  expect(JSON.stringify(init.body ?? "")).not.toContain("secret-grant");
  expect(getSession()?.grantId).toBe("grant-1");
});

test("runner {code,message} errors map to RunnerError", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextStatus = 403;
  nextBody = { code: "forbidden", message: "Grant does not allow this operation" };
  const error = await listProjects("https://runner.example").catch((e: unknown) => e);
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.code).toBe("forbidden");
    expect(error.status).toBe(403);
  }
});

test("calls without a grant refuse before touching the network", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  const error = await listProjects("https://runner.example").catch((e: unknown) => e);
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.code).toBe("not_paired");
  }
  expect(seen.length).toBe(0);
});
