// Transport proof against a stubbed same-origin proxy: requests carry the
// console CSRF header and cookies, never an Authorization bearer, redirects
// fail closed, and both runner error shapes map to RunnerError.

import { afterEach, expect, test } from "vite-plus/test";
import {
  d1Query,
  deleteManyObjects,
  deleteObject,
  downloadObject,
  listDatabases,
  listObjects,
  tableRows,
  uploadObject,
  uploadTimeoutMs,
} from "../../_data/client.ts";
import { deleteEnv, listEnv, putLimits, setEnv, verifyDomain } from "../../_project/client.ts";
import {
  getLogHistory,
  getMetrics,
  listTargets,
  triageError,
} from "../../_observability/client.ts";
import { listDeployments } from "../../_deployments/client.ts";
import { listProjects } from "../../_instance/client.ts";
import { RunnerError } from "./transport.ts";

const realFetch = globalThis.fetch;
const BASE = "/api/i/inst-1";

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
  seen = [];
  nextStatus = 200;
  nextBody = { projects: [] };
});

test("calls go same-origin through the proxy with cookies and CSRF header, no bearer", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  await listProjects(BASE);
  expect(seen.length).toBe(1);
  expect(seen[0]?.url).toBe("/api/i/inst-1/projects");
  const init = seen[0]?.init ?? {};
  const headers = new Headers(init.headers);
  expect(headers.get("x-noite-console")).toBe("1");
  expect(headers.get("authorization")).toBeNull();
  expect(init.redirect).toBe("error");
  expect(init.credentials).toBe("same-origin");
  expect(init.cache).toBe("no-store");
});

test("runner {code,message} errors map to RunnerError", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextStatus = 403;
  nextBody = { code: "forbidden", message: "Grant does not allow this operation" };
  const error = await listProjects(BASE).catch((e: unknown) => e);
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.code).toBe("forbidden");
    expect(error.status).toBe(403);
  }
});

test("deploy history carries cursor, status, and target filters", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextBody = { deployments: [] };
  await listDeployments(BASE, "p1", {
    cursor: "c1",
    limit: 10,
    status: "serving",
    targetId: "t1",
  });
  expect(seen[0]?.url).toBe(
    "/api/i/inst-1/projects/p1/deployments?cursor=c1&limit=10&status=serving&targetId=t1",
  );
});

test("metrics and log history carry the window", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextBody = [];
  await getMetrics(BASE, "p1", { hours: 6 });
  expect(seen[0]?.url).toBe("/api/i/inst-1/projects/p1/metrics?hours=6");
  await getLogHistory(BASE, "p1", { hours: 6, limit: 50 });
  expect(seen[1]?.url).toBe("/api/i/inst-1/projects/p1/logs?hours=6&limit=50");
  await listTargets(BASE, "p1");
  expect(seen[2]?.url).toBe("/api/i/inst-1/projects/p1/targets");
});

test("triage sends PATCH with the status body", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextBody = { ok: true };
  await triageError(BASE, "p1", "fp1", { status: "resolved" });
  expect(seen[0]?.url).toBe("/api/i/inst-1/projects/p1/errors/fp1");
  expect(seen[0]?.init.method).toBe("PATCH");
  expect(seen[0]?.init.body).toBe(JSON.stringify({ status: "resolved" }));
});

test("env set posts the value, delete sends DELETE", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextBody = { name: "A", secret: true, updatedAt: "t", value: "" };
  await setEnv(BASE, "p1", { name: "A", value: "s3cr3t" });
  expect(seen[0]?.init.method).toBe("POST");
  expect(seen[0]?.init.body).toBe(JSON.stringify({ name: "A", value: "s3cr3t" }));
  await deleteEnv(BASE, "p1", "A");
  expect(seen[1]?.url).toBe("/api/i/inst-1/projects/p1/env/A");
  expect(seen[1]?.init.method).toBe("DELETE");
});

test("limits replace sends PUT with explicit nulls", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextBody = {};
  await putLimits(BASE, "p1", { appRpm: null, memoryMb: 512 });
  expect(seen[0]?.url).toBe("/api/i/inst-1/projects/p1/limits");
  expect(seen[0]?.init.method).toBe("PUT");
  expect(seen[0]?.init.body).toBe(JSON.stringify({ appRpm: null, memoryMb: 512 }));
});

test("rows and raw queries post their bodies", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextBody = { columns: [], page: 0, pageSize: 25, rows: [], table: "users", total: 0 };
  await tableRows(BASE, "p1", "db", "users", { page: 1, search: "a@" });
  expect(seen[0]?.url).toBe("/api/i/inst-1/projects/p1/data/d1/db/tables/users/rows");
  expect(seen[0]?.init.method).toBe("POST");
  nextBody = { columns: ["n"], rows: [["1"]], truncated: false };
  await d1Query(BASE, "p1", "db", { sql: "SELECT 1" });
  expect(seen[1]?.url).toBe("/api/i/inst-1/projects/p1/data/d1/db/query");
  expect(seen[1]?.init.body).toBe(JSON.stringify({ sql: "SELECT 1" }));
});

test("data calls address a preview target with ?target=", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextBody = { databases: [] };
  await listDatabases(BASE, "p1", "t-preview");
  expect(seen[0]?.url).toBe("/api/i/inst-1/projects/p1/data/d1?target=t-preview");
  nextBody = [];
  await listEnv(BASE, "p1", "t-preview");
  expect(seen[1]?.url).toBe("/api/i/inst-1/projects/p1/env?target=t-preview");
});

test("object listing carries prefix, cursor, and limit", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextBody = { appId: "a", appSlug: "s", bucket: "b", folders: [], objects: [], prefix: "" };
  await listObjects(BASE, "p1", "bkt", { cursor: "c1", limit: 50, prefix: "a/b " });
  expect(seen[0]?.url).toBe(
    "/api/i/inst-1/projects/p1/data/r2/bkt?prefix=a%2Fb+&cursor=c1&limit=50",
  );
});

test("download fetches bytes same-origin, never a token URL", async () => {
  globalThis.fetch = (async (
    url: string | URL | Request,
    init?: RequestInit,
  ): Promise<Response> => {
    seen.push({ init: init ?? {}, url: String(url) });
    return new Response(new Uint8Array([104, 105]), {
      status: 200,
      headers: { "content-type": "text/html" },
    });
  }) as typeof fetch;
  const blob = await downloadObject(BASE, "p1", "bkt", "a/b.bin");
  expect(seen.length).toBe(1);
  const init = seen[0]?.init ?? {};
  expect(new Headers(init.headers).get("x-noite-console")).toBe("1");
  expect(new Headers(init.headers).get("authorization")).toBeNull();
  expect(init.credentials).toBe("same-origin");
  expect(seen[0]?.url).toBe("/api/i/inst-1/projects/p1/data/r2/bkt/object/raw?key=a%2Fb.bin");
  expect(blob.type).toBe("application/octet-stream");
  expect(await blob.text()).toBe("hi");
});

test("upload PUTs the file itself with content type, no duplex wrapper", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextBody = { bytes: 5, key: "a.txt", ok: true };
  const file = new File(["hello"], "a.txt", { type: "text/plain" });
  const result = await uploadObject(BASE, "p1", "bkt", "a.txt", file);
  expect(result).toEqual({ bytes: 5, key: "a.txt", ok: true });
  expect(seen[0]?.url).toBe("/api/i/inst-1/projects/p1/data/r2/bkt/object?key=a.txt");
  const init = seen[0]?.init ?? {};
  expect(init.method).toBe("PUT");
  expect(init.body).toBe(file);
  expect("duplex" in init).toBe(false);
  expect(new Headers(init.headers).get("content-type")).toContain("text/plain");
  expect(new Headers(init.headers).get("x-noite-console")).toBe("1");
});

test("upload timeout scales with size and caps so stalls still fail", () => {
  expect(uploadTimeoutMs(0)).toBe(30_000);
  expect(uploadTimeoutMs(5)).toBe(30_000);
  expect(uploadTimeoutMs(10 * 1024 * 1024)).toBe(60_000);
  expect(uploadTimeoutMs(100 * 1024 * 1024 * 1024)).toBe(300_000);
});

test("deletes hit the object and multi-delete paths", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextBody = { deleted: 1, ok: true };
  await deleteObject(BASE, "p1", "bkt", "a.txt");
  expect(seen[0]?.url).toBe("/api/i/inst-1/projects/p1/data/r2/bkt/object?key=a.txt");
  expect(seen[0]?.init.method).toBe("DELETE");
  await deleteManyObjects(BASE, "p1", "bkt", { keys: ["a.txt", "b.txt"] });
  expect(seen[1]?.url).toBe("/api/i/inst-1/projects/p1/data/r2/bkt/delete");
  expect(seen[1]?.init.method).toBe("POST");
});

test("a 503 shed-load error carries the Retry-After delay", async () => {
  globalThis.fetch = (async () =>
    new Response(JSON.stringify({ code: "transfer_busy", message: "lane full, retry" }), {
      headers: { "content-type": "application/json", "retry-after": "5" },
      status: 503,
    })) as unknown as typeof fetch;
  const error = await listDatabases(BASE, "p1").catch((e: unknown) => e);
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.status).toBe(503);
    expect(error.code).toBe("transfer_busy");
    expect(error.retryAfterMs).toBe(5000);
  }
});

test("a failed domain verify keeps its typed code and TXT hint", async () => {
  globalThis.fetch = stubFetch as typeof fetch;
  nextStatus = 400;
  nextBody = {
    code: "invalid_request",
    message: "no TXT record at _noite-challenge.example.com yet — create it, then verify again",
  };
  const error = await verifyDomain(BASE, "p1", { hostname: "example.com" }).catch(
    (e: unknown) => e,
  );
  expect(error).toBeInstanceOf(RunnerError);
  if (error instanceof RunnerError) {
    expect(error.code).toBe("invalid_request");
    expect(error.message).toContain("_noite-challenge.example.com");
  }
});
