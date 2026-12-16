// Data page regressions: touching Target must never reset the project
// form, and every Load button must render loading/error/empty states.

import { afterEach, expect, test } from "vite-plus/test";
import { render } from "ilha/test";

import { loadConsole } from "./_lib/console.ts";
import DataPage from "./data.tsx";

const ME = {
  user: { id: "user-1", name: "Test", email: "test@example.com" },
  instances: [
    {
      id: "inst-1",
      kind: "connected",
      displayName: "Test instance",
      apiOrigin: "http://api.noite.localhost:9080",
      issuer: "http://api.noite.localhost:9080",
      scope: "project:read project:data:read project:data:write",
      scopes: ["project:read", "project:data:read", "project:data:write"],
      status: "ok",
      statusMessage: null,
      createdAt: 1,
      updatedAt: 1,
      lastUsedAt: 1,
    },
  ],
  currentInstanceId: "inst-1",
};

const PRODUCTION = { id: "tgt-prod", kind: "production", sourceRef: "production" };
const PREVIEW = { id: "tgt-feat", kind: "preview", sourceRef: "refs/heads/feat" };

let targetsResponse: unknown[] = [PRODUCTION, PREVIEW];
let d1Response: { status: number; body: unknown } = { body: { databases: [] }, status: 200 };
let doResponse: { status: number; body: unknown } = { body: { classes: [] }, status: 200 };
let r2Response: { status: number; body: unknown } = { body: { buckets: [] }, status: 200 };
let realFetch: typeof fetch | undefined;

function stubFetch(): void {
  realFetch = globalThis.fetch;
  globalThis.fetch = (async (input: unknown) => {
    const url = String(input);
    if (url === "/api/me" || url.startsWith("/api/me?")) {
      return new Response(JSON.stringify(ME), { status: 200 });
    }
    if (url.endsWith("/targets")) {
      return new Response(JSON.stringify(targetsResponse), { status: 200 });
    }
    if (url.includes("/data/d1")) {
      return new Response(JSON.stringify(d1Response.body), { status: d1Response.status });
    }
    if (url.includes("/data/do")) {
      return new Response(JSON.stringify(doResponse.body), { status: doResponse.status });
    }
    if (url.includes("/data/r2")) {
      return new Response(JSON.stringify(r2Response.body), { status: r2Response.status });
    }
    return new Response(JSON.stringify({ code: "not_found", message: "nope" }), {
      status: 404,
    });
  }) as typeof fetch;
}

afterEach(() => {
  targetsResponse = [PRODUCTION, PREVIEW];
  d1Response = { body: { databases: [] }, status: 200 };
  doResponse = { body: { classes: [] }, status: 200 };
  r2Response = { body: { buckets: [] }, status: 200 };
  if (realFetch !== undefined) {
    globalThis.fetch = realFetch;
    realFetch = undefined;
  }
});

async function pairAndLoadTargets() {
  await loadConsole(true);
  const ui = render(DataPage);
  await ui.settled();
  await ui.input("#data-project", "proj-1");
  await ui.click('section[aria-label="Project"] button');
  await ui.settled();
  return ui;
}

test("a target round trip keeps the project form", async () => {
  stubFetch();
  const ui = await pairAndLoadTargets();
  expect(ui.query("#data-target")).not.toBeNull();
  expect(ui.queryAll("#data-target option")).toHaveLength(2);

  await ui.change("#data-target", "tgt-feat");
  await ui.settled();
  expect(ui.errors).toEqual([]);
  expect(ui.query<HTMLInputElement>("#data-project")?.value).toBe("proj-1");
  expect(ui.query("#data-target")).not.toBeNull();
  // The panels re-address the preview target without losing the form.
  expect(ui.queryAll("#data-target option")).toHaveLength(2);

  await ui.change("#data-target", "");
  await ui.settled();
  expect(ui.errors).toEqual([]);
  expect(ui.query<HTMLInputElement>("#data-project")?.value).toBe("proj-1");
  expect(ui.query("#data-target")).not.toBeNull();
  expect(ui.queryAll("#data-target option")).toHaveLength(2);
  expect(ui.query('section[aria-label="D1 databases"]')).not.toBeNull();
  ui.unmount();
});

test("a target round trip keeps the project form on a hydrated mount", async () => {
  stubFetch();
  await loadConsole(true);
  const ui = render(DataPage, { ssr: true });
  await ui.settled();
  expect(ui.errors).toEqual([]);
  await ui.input("#data-project", "proj-1");
  await ui.click('section[aria-label="Project"] button');
  await ui.settled();
  expect(ui.query("#data-target")).not.toBeNull();

  await ui.change("#data-target", "tgt-feat");
  await ui.settled();
  await ui.change("#data-target", "");
  await ui.settled();
  expect(ui.errors).toEqual([]);
  expect(ui.query<HTMLInputElement>("#data-project")?.value).toBe("proj-1");
  expect(ui.query("#data-target")).not.toBeNull();
  ui.unmount();
});

test("reloading targets keeps a still-present selection", async () => {
  stubFetch();
  const ui = await pairAndLoadTargets();
  await ui.change("#data-target", "tgt-feat");
  await ui.settled();

  await ui.click('section[aria-label="Project"] button');
  await ui.settled();
  expect(ui.query<HTMLInputElement>("#data-target")?.value).toBe("tgt-feat");

  // A target gone from the list falls back to production.
  targetsResponse = [PRODUCTION];
  await ui.click('section[aria-label="Project"] button');
  await ui.settled();
  expect(ui.query<HTMLInputElement>("#data-target")?.value).toBe("");
  expect(ui.query<HTMLInputElement>("#data-project")?.value).toBe("proj-1");
  ui.unmount();
});

test("empty storage renders an empty state with a reload, not silence", async () => {
  stubFetch();
  const ui = await pairAndLoadTargets();

  await ui.click('section[aria-label="D1 databases"] button');
  await ui.settled();
  expect(ui.errors).toEqual([]);
  expect(ui.text()).toContain("No D1 databases in this target's storage yet.");
  expect(ui.text()).toContain("Reload databases");

  await ui.click('section[aria-label="Durable Object classes"] button');
  await ui.settled();
  expect(ui.errors).toEqual([]);
  expect(ui.text()).toContain("No Durable Object classes in this target's storage yet.");
  expect(ui.text()).toContain("Reload classes");

  await ui.click('section[aria-label="R2 buckets"] button');
  await ui.settled();
  expect(ui.errors).toEqual([]);
  expect(ui.text()).toContain("No R2 buckets in this target's storage yet.");
  expect(ui.text()).toContain("Reload buckets");
  ui.unmount();
});

test("a failed list surfaces the runner error instead of silence", async () => {
  d1Response = { body: { code: "internal", message: "boom" }, status: 500 };
  stubFetch();
  const ui = await pairAndLoadTargets();

  await ui.click('section[aria-label="D1 databases"] button');
  await ui.settled();
  expect(ui.text()).toContain("internal");
  expect(ui.text()).toContain("boom");
  // The Load button stays so the read can be retried.
  expect(ui.text()).toContain("Load databases");
  ui.unmount();
});

test("typing a new project id does not remount the loaded views", async () => {
  stubFetch();
  const ui = await pairAndLoadTargets();
  await ui.click('section[aria-label="D1 databases"] button');
  await ui.settled();
  expect(ui.text()).toContain("No D1 databases in this target's storage yet.");

  // Panels key on the last loaded project, never on the live input: the
  // in-progress id must neither remount the panels nor hide the combobox.
  await ui.input("#data-project", "proj-2");
  await ui.settled();
  expect(ui.errors).toEqual([]);
  expect(ui.query("#data-target")).not.toBeNull();
  expect(ui.queryAll("#data-target option")).toHaveLength(2);
  expect(ui.text()).toContain("No D1 databases in this target's storage yet.");
  expect(ui.text()).toContain("Reload databases");
  ui.unmount();
});
