import { afterEach, expect, test } from "vite-plus/test";

import { render, renderHtml } from "ilha/test";

import { loadConsole } from "./_lib/console.ts";
import Home from "./index.tsx";

const realFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = realFetch;
});

test("the home page explains the console model and links to instances", async () => {
  const html = await renderHtml(() => <Home />, { markers: false, snapshot: false });
  expect(html).toContain("Noite Console");
  expect(html).not.toContain("localStorage");
  expect(html).not.toContain("sessionStorage");
  expect(html).toContain('href="/instances"');
  expect(html).toContain('href="/account"');
});

test("a loaded console session names the current instance", async () => {
  globalThis.fetch = (async () =>
    new Response(
      JSON.stringify({
        user: { id: "u1", name: "Ada", email: "ada@example.com" },
        instances: [
          {
            id: "inst-1",
            kind: "connected",
            displayName: "Production",
            apiOrigin: "https://api.noite.now",
            issuer: "https://api.noite.now",
            scope: "project:read",
            scopes: ["project:read"],
            status: "ok",
            statusMessage: null,
            createdAt: 1,
            updatedAt: 1,
            lastUsedAt: 1,
          },
        ],
        currentInstanceId: "inst-1",
      }),
      { status: 200 },
    )) as unknown as typeof fetch;
  await loadConsole(true);
  const ui = render(Home);
  await ui.settled();
  expect(ui.text()).toContain("Production");
  expect(ui.text()).toContain("https://api.noite.now");
  expect(ui.text()).toContain("Open projects");
  ui.unmount();
});
