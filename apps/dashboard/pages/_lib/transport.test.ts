// Transport proof against a stubbed fetch: the bearer travels in exactly
// one place (the `Authorization` header), redirects fail closed, cookies
// stay out, and both runner error shapes map to `RunnerError`. This is the
// fetch-layer verification that stands in for a live runner until the
// Farol dev path (`make dev` + `NOITE_DASHBOARD_ORIGINS`) is up.

import { afterEach, expect, test } from "vite-plus/test";
import {
  d1DeleteRows,
  d1Query,
  d1Write,
  deleteEnv,
  deleteManyObjects,
  deleteObject,
  downloadObject,
  getLogHistory,
  getMetrics,
  inspectDoClass,
  listBuckets,
  listDatabases,
  listDeployments,
  listDoClasses,
  listEnv,
  listObjects,
  listProjects,
  listTargets,
  objectPreview,
  putLimits,
  RunnerError,
  setEnv,
  tableRows,
  tableSchema,
  triageError,
  uploadObject,
  uploadTimeoutMs,
  verifyDomain,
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
      kind: "pairing",
      expiresAt: null,
      grantId: "grant-1",
      principalId: "agent",
      runnerUrl: "https://runner.example",
      scope: "project:read",
      scopes: ["project:read"],
      resource: null,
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
    "https://runner.example/api/v1/projects/p1/deployments?cursor=c1&limit=10&status=serving&targetId=t1",
  );
});

test("targets list needs no query", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = [];
  await listTargets("https://runner.example", "p1");
  expect(seen[0]?.url).toBe("https://runner.example/api/v1/projects/p1/targets");
});

test("metrics and log history carry the window", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = [];
  await getMetrics("https://runner.example", "p1", { hours: 6 });
  expect(seen[0]?.url).toBe("https://runner.example/api/v1/projects/p1/metrics?hours=6");
  await getLogHistory("https://runner.example", "p1", { hours: 6, limit: 50 });
  expect(seen[1]?.url).toBe("https://runner.example/api/v1/projects/p1/logs?hours=6&limit=50");
});

test("triage sends PATCH with the status body", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { ok: true };
  await triageError("https://runner.example", "p1", "fp1", { status: "resolved" });
  expect(seen[0]?.url).toBe("https://runner.example/api/v1/projects/p1/errors/fp1");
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
  expect(seen[1]?.url).toBe("https://runner.example/api/v1/projects/p1/env/A");
  expect(seen[1]?.init.method).toBe("DELETE");
});

test("limits replace sends PUT with explicit nulls", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = {};
  await putLimits("https://runner.example", "p1", { appRpm: null, memoryMb: 512 });
  expect(seen[0]?.url).toBe("https://runner.example/api/v1/projects/p1/limits");
  expect(seen[0]?.init.method).toBe("PUT");
  expect(seen[0]?.init.body).toBe(JSON.stringify({ appRpm: null, memoryMb: 512 }));
});

test("rows post the page body to the table path", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { columns: [], page: 0, pageSize: 25, rows: [], table: "users", total: 0 };
  await tableRows("https://runner.example", "p1", "db", "users", { page: 1, search: "a@" });
  expect(seen[0]?.url).toBe(
    "https://runner.example/api/v1/projects/p1/data/d1/db/tables/users/rows",
  );
  expect(seen[0]?.init.method).toBe("POST");
  expect(seen[0]?.init.body).toBe(JSON.stringify({ page: 1, search: "a@" }));
  await tableSchema("https://runner.example", "p1", "db", "users");
  expect(seen[1]?.url).toBe(
    "https://runner.example/api/v1/projects/p1/data/d1/db/tables/users/schema",
  );
});

test("raw query and curated writes post their bodies", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { columns: ["n"], rows: [["1"]], truncated: false };
  await d1Query("https://runner.example", "p1", "db", { sql: "SELECT 1" });
  expect(seen[0]?.url).toBe("https://runner.example/api/v1/projects/p1/data/d1/db/query");
  expect(seen[0]?.init.method).toBe("POST");
  expect(seen[0]?.init.body).toBe(JSON.stringify({ sql: "SELECT 1" }));
  nextBody = { deleted: 0, ok: true };
  await d1Write("https://runner.example", "p1", "db", {
    key: { id: "7" },
    op: "update",
    table: "users",
    values: { email: "b@c.d" },
  });
  expect(seen[1]?.url).toBe("https://runner.example/api/v1/projects/p1/data/d1/db/write");
  expect(seen[1]?.init.body).toBe(
    JSON.stringify({ key: { id: "7" }, op: "update", table: "users", values: { email: "b@c.d" } }),
  );
  await d1DeleteRows("https://runner.example", "p1", "db", {
    keys: [{ id: "7" }],
    table: "users",
  });
  expect(seen[2]?.url).toBe("https://runner.example/api/v1/projects/p1/data/d1/db/delete-rows");
});

test("DO inspection and bucket listing hit the data paths", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { classes: [] };
  await listDatabases("https://runner.example", "p1");
  expect(seen[0]?.url).toBe("https://runner.example/api/v1/projects/p1/data/d1");
  await listDoClasses("https://runner.example", "p1");
  expect(seen[1]?.url).toBe("https://runner.example/api/v1/projects/p1/data/do");
  nextBody = { className: "C", instances: [], truncated: false };
  await inspectDoClass("https://runner.example", "p1", "C");
  expect(seen[2]?.url).toBe("https://runner.example/api/v1/projects/p1/data/do/C");
  await listBuckets("https://runner.example", "p1");
  expect(seen[3]?.url).toBe("https://runner.example/api/v1/projects/p1/data/r2");
});

test("data calls address a preview target with ?target=", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { databases: [] };
  await listDatabases("https://runner.example", "p1", "t-preview");
  expect(seen[0]?.url).toBe("https://runner.example/api/v1/projects/p1/data/d1?target=t-preview");
  nextBody = { classes: [] };
  await listDoClasses("https://runner.example", "p1", "t-preview");
  expect(seen[1]?.url).toBe("https://runner.example/api/v1/projects/p1/data/do?target=t-preview");
  nextBody = [] as unknown as Record<string, unknown>;
  await listEnv("https://runner.example", "p1", "t-preview");
  expect(seen[2]?.url).toBe("https://runner.example/api/v1/projects/p1/env?target=t-preview");
});

test("object listing carries prefix, cursor, and limit", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { appId: "a", appSlug: "s", bucket: "b", folders: [], objects: [], prefix: "" };
  await listObjects("https://runner.example", "p1", "bkt", {
    cursor: "c1",
    limit: 50,
    prefix: "a/b ",
  });
  expect(seen[0]?.url).toBe(
    "https://runner.example/api/v1/projects/p1/data/r2/bkt?prefix=a%2Fb+&cursor=c1&limit=50",
  );
  nextBody = { key: "a/b.txt", size: 3, text: "hi", truncated: false };
  await objectPreview("https://runner.example", "p1", "bkt", "a/b.txt");
  expect(seen[1]?.url).toBe(
    "https://runner.example/api/v1/projects/p1/data/r2/bkt/object?key=a%2Fb.txt",
  );
});

test("download fetches bytes with the bearer, never a token URL", async () => {
  pair();
  globalThis.fetch = (async (
    url: string | URL | Request,
    init?: RequestInit,
  ): Promise<Response> => {
    seen.push({ init: init ?? {}, url: String(url) });
    return new Response(new Uint8Array([104, 105]), { status: 200 });
  }) as typeof fetch;
  const blob = await downloadObject("https://runner.example", "p1", "bkt", "a/b.bin");
  expect(seen.length).toBe(1);
  const init = seen[0]?.init ?? {};
  expect(new Headers(init.headers).get("authorization")).toBe("Bearer secret-grant");
  expect(init.redirect).toBe("error");
  expect(init.credentials).toBe("omit");
  expect(seen[0]?.url).toBe(
    "https://runner.example/api/v1/projects/p1/data/r2/bkt/object/raw?key=a%2Fb.bin",
  );
  expect(seen[0]?.url).not.toContain("secret-grant");
  expect(await blob.text()).toBe("hi");
});

test("upload PUTs the file itself with the content type, no duplex wrapper", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { bytes: 5, key: "a.txt", ok: true };
  const file = new File(["hello"], "a.txt", { type: "text/plain" });
  const result = await uploadObject("https://runner.example", "p1", "bkt", "a.txt", file);
  expect(result).toEqual({ bytes: 5, key: "a.txt", ok: true });
  expect(seen[0]?.url).toBe(
    "https://runner.example/api/v1/projects/p1/data/r2/bkt/object?key=a.txt",
  );
  const init = seen[0]?.init ?? {};
  expect(init.method).toBe("PUT");
  // The `File` itself is the body so the browser streams it from disk:
  // a `ReadableStream` wrapper would need `duplex: "half"` (HTTP/2+ only)
  // and break uploads on HTTP/1.1 runners.
  expect(init.body).toBe(file);
  expect("duplex" in init).toBe(false);
  expect(new Headers(init.headers).get("authorization")).toBe("Bearer secret-grant");
  expect(new Headers(init.headers).get("content-type")).toContain("text/plain");
  expect(init.redirect).toBe("error");
  expect(init.credentials).toBe("omit");
});

test("upload timeout scales with size and caps so stalls still fail", () => {
  expect(uploadTimeoutMs(0)).toBe(30_000);
  expect(uploadTimeoutMs(5)).toBe(30_000);
  expect(uploadTimeoutMs(10 * 1024 * 1024)).toBe(60_000);
  expect(uploadTimeoutMs(100 * 1024 * 1024 * 1024)).toBe(300_000);
});

test("deletes hit the object and multi-delete paths", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextBody = { deleted: 1, ok: true };
  await deleteObject("https://runner.example", "p1", "bkt", "a.txt");
  expect(seen[0]?.url).toBe(
    "https://runner.example/api/v1/projects/p1/data/r2/bkt/object?key=a.txt",
  );
  expect(seen[0]?.init.method).toBe("DELETE");
  await deleteManyObjects("https://runner.example", "p1", "bkt", { keys: ["a.txt", "b.txt"] });
  expect(seen[1]?.url).toBe("https://runner.example/api/v1/projects/p1/data/r2/bkt/delete");
  expect(seen[1]?.init.method).toBe("POST");
  expect(seen[1]?.init.body).toBe(JSON.stringify({ keys: ["a.txt", "b.txt"] }));
});

test("preview-only production data answers its own typed code", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextStatus = 403;
  nextBody = {
    code: "preview_data_shared",
    message: "preview targets share production storage; a production-scoped data grant is required",
  };
  const error = await listDatabases("https://runner.example", "p1").catch((e: unknown) => e);
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.status).toBe(403);
    expect(error.code).toBe("preview_data_shared");
    expect(error.message).toContain("production-scoped");
  }
});

test("an over-cap upload surfaces the 413 code", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextStatus = 413;
  nextBody = { code: "body_too_large", message: "Request body exceeds limit" };
  const error = await uploadObject(
    "https://runner.example",
    "p1",
    "bkt",
    "big.bin",
    new File(["x"], "big.bin"),
  ).catch((e: unknown) => e);
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.status).toBe(413);
    expect(error.code).toBe("body_too_large");
  }
});

test("a failed domain verify keeps its typed code and TXT hint", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextStatus = 400;
  nextBody = {
    code: "invalid_request",
    message: "no TXT record at _noite-challenge.example.com yet — create it, then verify again",
  };
  const error = await verifyDomain("https://runner.example", "p1", {
    hostname: "example.com",
  }).catch((e: unknown) => e);
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.code).toBe("invalid_request");
    expect(error.message).toContain("_noite-challenge.example.com");
  }
});

test("a 503 shed-load error carries the Retry-After delay", async () => {
  globalThis.fetch = (async () =>
    new Response(JSON.stringify({ code: "transfer_busy", message: "lane full, retry" }), {
      headers: { "content-type": "application/json", "retry-after": "5" },
      status: 503,
    })) as unknown as typeof fetch;
  pair();
  const error = await listDatabases("https://runner.example", "p1").catch((e: unknown) => e);
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.status).toBe(503);
    expect(error.code).toBe("transfer_busy");
    expect(error.retryAfterMs).toBe(5000);
  }
});

test("an error without Retry-After leaves the delay empty", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  pair();
  nextStatus = 403;
  nextBody = { code: "forbidden", message: "nope" };
  const error = await listDatabases("https://runner.example", "p1").catch((e: unknown) => e);
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.retryAfterMs).toBe(null);
  }
});
