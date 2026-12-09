import { expect, test } from "@playwright/test";
import type { APIRequestContext } from "@playwright/test";

import {
  appListenPort,
  createApp,
  deleteApp,
  grantToken,
  pushAppDir,
  runnerCall,
  waitForDeploy,
} from "./helpers";

// Tenant storage, headless: the sample app (e2e/test) binds R2
// `uploads`, the `Counter` Durable Object and D1 `demo`, so this spec pins
// the runner's storage endpoints against a real Worker — the runner's
// listing/upload/delete go through `cello r2`, the D1 reads/writes through
// the runner's D1 endpoints, and the app's own bindings are the referee
// for every write. No browser: the runner API plus tenant HTTP.
//
// Hermetic: the file deploys its own copy of the sample (in the first test;
// tests run serially within a file, so the later tests reuse it) instead of
// borrowing another file's app, so files may run in parallel in any order.

const SLUG = "storage-e2e";

const apiBase = process.env.E2E_API_BASE ?? "http://localhost:8080";

const runnerToken = (): string => {
  const token = process.env.E2E_RUNNER_TOKEN ?? "";

  if (!token) {
    throw new Error("E2E_RUNNER_TOKEN is not set");
  }

  return token;
};

const tenant = (port: number): string => `http://localhost:${port}`;

let deployedAppId: string | null = null;

test.afterAll(async ({ request }) => {
  await deleteApp(request, SLUG);
  deployedAppId = null;
});

const storageApp = (): string => {
  if (deployedAppId === null) {
    throw new Error("storage-e2e app was not deployed by the first test");
  }

  return deployedAppId;
};

interface StorageResource {
  id: string;
  kind: string;
  name: string;
}

interface R2Object {
  contentType?: string;
  key: string;
}

interface R2Listing {
  folders: { name?: string; prefix?: string }[];
  objects: R2Object[];
}

interface D1Table {
  name: string;
}

interface D1Rows {
  columns: string[];
  rows: unknown[][];
  total: number;
}

interface D1Schema {
  sql: string;
}

interface DoInstances {
  instances: { preview: string }[];
}

const storageJson = async <T>(
  request: APIRequestContext,
  path: string,
  init?: { body?: unknown; method?: "GET" | "POST" | "PUT" | "DELETE" }
): Promise<{ body: T; status: number }> => {
  const res = await runnerCall(
    request,
    `/v1/apps/${storageApp()}${path}`,
    init
  );

  // SAFETY: the caller names the exact response type of the storage endpoint it hit.
  return { body: res.body as T, status: res.status };
};

/** Mutating `/v2` calls under the lane grant (snapshots need
 * `project:data:write`, which the runner token lane does not carry). */
const grantCall = async <T>(
  request: APIRequestContext,
  path: string,
  init?: { body?: unknown; method?: "GET" | "POST" | "DELETE" }
): Promise<{ body: T; status: number }> => {
  const res = await request.fetch(`${apiBase}${path}`, {
    data: init?.body,
    headers: { authorization: `Bearer ${grantToken()}` },
    method: init?.method ?? "GET",
  });

  const text = await res.text();
  let parsed: unknown = text;

  try {
    parsed = JSON.parse(text);
  } catch {
    // Plain-text errors and empty bodies stay text.
  }

  // SAFETY: the caller names the exact response type of the snapshot endpoint it hit.
  return { body: parsed as T, status: res.status() };
};

/** The referee for every D1 write below: the runner's own D1 rows endpoint
 * reads exactly what the tenant database holds. */
const d1Total = async (
  request: APIRequestContext,
  search: string
): Promise<number> => {
  const { body, status } = await storageJson<D1Rows>(
    request,
    "/storage/d1/demo/tables/migration_probe/rows",
    {
      body: { filters: [], page: 0, pageSize: 25, search, sort: null },
      method: "POST",
    }
  );

  expect(status).toBe(200);

  return body.total;
};

test("the overview lists the app's storage resources by id", async ({
  request,
}) => {
  const grant = grantToken();

  const { appId } = await createApp(request, {
    name: "Storage E2E",
    slug: SLUG,
  });

  pushAppDir(grant, new URL("../test", import.meta.url), SLUG);
  const deploy = await waitForDeploy(request, appId);
  expect(deploy.status, deploy.log).toBe("success");
  deployedAppId = appId;

  const { body, status } = await storageJson<StorageResource[]>(
    request,
    "/storage"
  );

  expect(status).toBe(200);

  // The id the storage route parses: `{kind}:{name}` (DO adds its binding).
  const ids = body.map((row) => row.id);
  expect(ids).toContain("r2:uploads");
  expect(ids).toContain("d1:demo");
  expect(ids).toContain("do:COUNTER:Counter");
});

test("the D1 tables view lists a database past five tables", async ({
  request,
}) => {
  const appId = storageApp();
  const port = await appListenPort(request, appId);

  // Six tables: Cello applies workerd's SQLite budget to every cell, where
  // `SQLITE_LIMIT_COMPOUND_SELECT` is 5. The row counts used to be one
  // `SELECT … UNION ALL …` over the whole list, so a sixth table broke the
  // listing.
  const created = await request.get(`${tenant(port)}/d1-many-tables`);
  expect(created.ok()).toBe(true);

  const { body, status } = await storageJson<{ tables: D1Table[] }>(
    request,
    "/storage/d1/demo/tables"
  );

  expect(status).toBe(200);

  const names = body.tables.map((table) => table.name);

  for (let i = 1; i <= 6; i += 1) {
    expect(names).toContain(`extra_${i}`);
  }

  // The definition read carries the schema DDL and nothing else.
  const schema = await storageJson<D1Schema>(
    request,
    "/storage/d1/demo/tables/migration_probe/schema"
  );

  expect(schema.status).toBe(200);
  expect(schema.body.sql).toContain("CREATE TABLE migration_probe");
});

test("R2 objects round-trip through the runner with the Worker as referee", async ({
  request,
}) => {
  const appId = storageApp();
  const port = await appListenPort(request, appId);

  // Worker -> R2: GET /upload-test-txt stores test.txt as text/plain.
  const written = await request.get(`${tenant(port)}/upload-test-txt`);
  expect(written.ok()).toBe(true);

  const listed = await storageJson<R2Listing>(request, "/storage/r2/uploads");
  expect(listed.status).toBe(200);

  const testTxt = listed.body.objects.find(
    (object) => object.key === "test.txt"
  );

  expect(testTxt?.contentType).toContain("text/plain");

  // Runner -> R2: put a file whose key contains a space, then the Worker's
  // own binding reads back exactly what was uploaded.
  const put = await request.put(
    `${apiBase}/v1/apps/${appId}/storage/r2/uploads/object?key=${encodeURIComponent("my docs/note.txt")}`,
    {
      data: "noite e2e note\n",
      headers: {
        authorization: `Bearer ${runnerToken()}`,
        "content-type": "text/plain",
      },
    }
  );

  expect(put.ok(), await put.text()).toBe(true);

  const roundTrip = await request.get(
    `${tenant(port)}/files/${encodeURIComponent("my docs/note.txt")}`
  );

  expect(roundTrip.ok()).toBe(true);
  expect(await roundTrip.text()).toBe("noite e2e note\n");
  expect(roundTrip.headers()["content-type"]).toContain("text/plain");

  // Runner bulk-delete, then the Worker cannot find it any more.
  const deleted = await storageJson<{ deleted: number }>(
    request,
    "/storage/r2/uploads/delete",
    { body: { keys: ["my docs/note.txt"] }, method: "POST" }
  );

  expect(deleted.status).toBe(200);

  const gone = await request.get(
    `${tenant(port)}/files/${encodeURIComponent("my docs/note.txt")}`
  );

  expect(gone.status()).toBe(404);

  // Single delete of the Worker-written object; the listing lets go of it.
  const single = await storageJson<{ deleted: number }>(
    request,
    "/storage/r2/uploads/object?key=test.txt",
    { method: "DELETE" }
  );

  expect(single.status).toBe(200);

  const relisted = await storageJson<R2Listing>(request, "/storage/r2/uploads");

  expect(relisted.status).toBe(200);
  expect(
    relisted.body.objects.some((object) => object.key === "test.txt")
  ).toBe(false);
});

test("D1 rows insert, edit and delete through the runner endpoints", async ({
  request,
}) => {
  const marker = "e2e-probe-row";
  await expect.poll(() => d1Total(request, marker)).toBe(0);

  const inserted = await storageJson<{ ok: boolean }>(
    request,
    "/storage/d1/demo/write",
    {
      body: {
        op: "insert",
        table: "migration_probe",
        values: { id: "4242", note: marker },
      },
      method: "POST",
    }
  );

  expect(inserted.status).toBe(200);
  await expect.poll(() => d1Total(request, marker)).toBe(1);

  const updated = await storageJson<{ ok: boolean }>(
    request,
    "/storage/d1/demo/write",
    {
      body: {
        key: { id: "4242" },
        op: "update",
        table: "migration_probe",
        values: { note: `${marker}-edited` },
      },
      method: "POST",
    }
  );

  expect(updated.status).toBe(200);
  await expect.poll(() => d1Total(request, `${marker}-edited`)).toBe(1);

  const removed = await storageJson<{ deleted: number }>(
    request,
    "/storage/d1/demo/delete-rows",
    {
      body: { keys: [{ id: "4242" }], table: "migration_probe" },
      method: "POST",
    }
  );

  expect(removed.status).toBe(200);
  await expect.poll(() => d1Total(request, marker)).toBe(0);
});

test("the Durable Object view reads the instance's stored state", async ({
  request,
}) => {
  const port = await appListenPort(request, storageApp());

  // Calling the app advances the Counter and creates/adopts its instance.
  const visited = await request.get(`${tenant(port)}/`);
  expect(visited.ok()).toBe(true);

  // The DO surface is read-only (no write endpoints exist under it); the
  // instance's stored preview carries the count the app just wrote.
  const counter = await storageJson<DoInstances>(
    request,
    "/storage/do/Counter"
  );

  expect(counter.status).toBe(200);
  expect(counter.body.instances.length).toBeGreaterThan(0);

  const preview = counter.body.instances[0]?.preview ?? "";
  // The stored preview is the counter body's JSON (its probe contract).
  // SAFETY: the sample counter answers { n } (its probe contract).
  const parsed = JSON.parse(preview) as { n?: unknown };
  expect(Number.isInteger(parsed.n)).toBe(true);
});

test(
  "D1 snapshots round-trip through create, restore and delete",
  { tag: ["@fast"] },
  async ({ request }) => {
    // Self-contained: sharding can split this file, so this test deploys
    // its own copy of the sample instead of borrowing the first test's app.
    const grant = grantToken();

    const { appId } = await createApp(request, {
      name: "Snapshots E2E",
      slug: "snapshots-e2e",
    });

    pushAppDir(grant, new URL("../test", import.meta.url), "snapshots-e2e");
    const ready = await waitForDeploy(request, appId);
    expect(ready.status, ready.log).toBe("success");

    const marker = "e2e-snapshot-probe";
    const base = `/v2/projects/${appId}/data/d1/demo/snapshots`;

    const snapJson = async <T>(
      path: string,
      init?: { body?: unknown; method?: "GET" | "POST" | "DELETE" }
    ): Promise<{ body: T; status: number }> => {
      const res = await runnerCall(request, `/v1/apps/${appId}${path}`, init);

      // SAFETY: the caller names the exact response type of the storage endpoint it hit.
      return { body: res.body as T, status: res.status };
    };

    const rowsTotal = async (search: string): Promise<number> => {
      const { body, status } = await snapJson<D1Rows>(
        "/storage/d1/demo/tables/migration_probe/rows",
        {
          body: { filters: [], page: 0, pageSize: 25, search, sort: null },
          method: "POST",
        }
      );

      expect(status).toBe(200);

      return body.total;
    };

    // A marker row the restore must bring back.
    await expect.poll(() => rowsTotal(marker)).toBe(0);

    const inserted = await runnerCall(
      request,
      `/v1/apps/${appId}/storage/d1/demo/write`,
      {
        body: {
          op: "insert",
          table: "migration_probe",
          values: { id: "4243", note: marker },
        },
        method: "POST",
      }
    );

    expect(inserted.status).toBe(200);
    await expect.poll(() => rowsTotal(marker)).toBe(1);

    // Create snapshots the dump with the marker row in it.
    const created = await grantCall<{ id: string; database: string }>(
      request,
      base,
      { body: { note: "e2e round-trip" }, method: "POST" }
    );

    expect(created.status).toBe(201);
    const snapshotId = created.body.id;
    expect(snapshotId.length).toBeGreaterThan(0);

    const listed = await grantCall<{ snapshots: { id: string }[] }>(
      request,
      base
    );

    expect(listed.status).toBe(200);
    expect(listed.body.snapshots.map((s) => s.id)).toContain(snapshotId);

    // Lose the row, then restore it from the dump.
    const removed = await snapJson<{ deleted: number }>(
      "/storage/d1/demo/delete-rows",
      {
        body: { keys: [{ id: "4243" }], table: "migration_probe" },
        method: "POST",
      }
    );

    expect(removed.status).toBe(200);
    await expect.poll(() => rowsTotal(marker)).toBe(0);

    const restored = await grantCall<{ restored: { id: string } }>(
      request,
      `${base}/${snapshotId}/restore`,
      { method: "POST" }
    );

    expect(restored.status).toBe(200);
    expect(restored.body.restored.id).toBe(snapshotId);
    await expect.poll(() => rowsTotal(marker)).toBe(1);

    // The download presigns offline; delete drops the dump.
    const downloaded = await grantCall<{ downloadUrl: string }>(
      request,
      `${base}/${snapshotId}`
    );

    expect(downloaded.status).toBe(200);
    expect(downloaded.body.downloadUrl).toContain(snapshotId);

    const deleted = await grantCall<unknown>(request, `${base}/${snapshotId}`, {
      method: "DELETE",
    });

    expect(deleted.status).toBe(204);

    await deleteApp(request, "snapshots-e2e");
  }
);
