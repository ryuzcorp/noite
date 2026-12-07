// Transport proof against a stubbed fetch: the bearer travels in exactly
// one place (the `Authorization` header), redirects fail closed, cookies
// stay out, and both runner error shapes map to `RunnerError`. This is the
// fetch-layer verification that stands in for a live runner until the
// Farol dev path (`make dev` + `NOITE_DASHBOARD_ORIGINS`) is up.

import { afterEach, expect, test } from "bun:test";

import {
  deleteEnv,
  getLogHistory,
  getMetrics,
  listDeployments,
  listProjects,
  listTargets,
  putLimits,
  RunnerError,
  setEnv,
  triageError,
} from "./runner.ts";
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

test("deploy history carries cursor, status, and target filters", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { deployments: [] };
  await listDeployments("https://runner.example", "p1", {
    cursor: "c1",
    limit: 10,
    status: "serving",
    targetId: "t1",
  });
  expect(seen.length).toBe(1);
  const url = seen[0]?.url ?? "";
  expect(url).toBe(
    "https://runner.example/v2/projects/p1/deployments?cursor=c1&limit=10&status=serving&targetId=t1",
  );
});

test("targets list needs no query", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = [];
  await listTargets("https://runner.example", "p1");
  expect(seen[0]?.url).toBe("https://runner.example/v2/projects/p1/targets");
});

test("metrics and log history carry the window", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = [];
  await getMetrics("https://runner.example", "p1", { hours: 6 });
  expect(seen[0]?.url).toBe("https://runner.example/v2/projects/p1/metrics?hours=6");
  await getLogHistory("https://runner.example", "p1", { hours: 6, limit: 50 });
  expect(seen[1]?.url).toBe("https://runner.example/v2/projects/p1/logs?hours=6&limit=50");
});

test("triage sends PATCH with the status body", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { ok: true };
  await triageError("https://runner.example", "p1", "fp1", { status: "resolved" });
  expect(seen[0]?.url).toBe("https://runner.example/v2/projects/p1/errors/fp1");
  expect(seen[0]?.init.method).toBe("PATCH");
  expect(seen[0]?.init.body).toBe(JSON.stringify({ status: "resolved" }));
});

test("env set posts the value, delete sends DELETE", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { name: "A", secret: true, updatedAt: "t", value: "" };
  await setEnv("https://runner.example", "p1", { name: "A", value: "s3cr3t" });
  expect(seen[0]?.init.method).toBe("POST");
  expect(seen[0]?.init.body).toBe(JSON.stringify({ name: "A", value: "s3cr3t" }));
  await deleteEnv("https://runner.example", "p1", "A");
  expect(seen[1]?.url).toBe("https://runner.example/v2/projects/p1/env/A");
  expect(seen[1]?.init.method).toBe("DELETE");
});

test("limits replace sends PUT with explicit nulls", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = {};
  await putLimits("https://runner.example", "p1", { appRpm: null, memoryMb: 512 });
  expect(seen[0]?.url).toBe("https://runner.example/v2/projects/p1/limits");
  expect(seen[0]?.init.method).toBe("PUT");
  expect(seen[0]?.init.body).toBe(JSON.stringify({ appRpm: null, memoryMb: 512 }));
});
