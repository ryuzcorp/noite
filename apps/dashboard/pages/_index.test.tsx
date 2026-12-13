import { afterEach, expect, test } from "vite-plus/test";

import { render, renderHtml } from "ilha/test";

import { clearSession, getSession, setSession } from "./_lib/session.ts";
import Home from "./index.tsx";

test("the sign-in page explains the trust model", async () => {
  const html = await renderHtml(() => <Home />, { markers: false, snapshot: false });
  expect(html).toContain("Sign in with a passkey");
  expect(html).toContain("Runner API origin");
  expect(html).toContain("lives in memory only");
  // The token lives in memory only: no persistence copy anywhere in markup.
  expect(html).not.toContain("localStorage");
  expect(html).not.toContain("sessionStorage");
  // All three sign-in methods stay directly discoverable in the tab list.
  expect(html).toContain("Passkey");
  expect(html).toContain("Operator grant");
  expect(html).toContain("Break-glass");
});

afterEach(() => {
  clearSession();
  globalThis.localStorage.clear();
});

test("a remembered runner URL prefills the form for one-click sign-in", async () => {
  globalThis.localStorage.setItem("noite.runner-url", "https://api.example.com");
  globalThis.localStorage.setItem("noite.runner-scopes", "project:read project:data:read");
  const ui = render(Home);
  await ui.settled();
  expect(ui.query<HTMLInputElement>("#runner-url")?.value).toBe("https://api.example.com");
  expect(ui.text()).toContain("Forget remembered URL");
  ui.unmount();
});

test("forgetting drops the remembered URL", async () => {
  globalThis.localStorage.setItem("noite.runner-url", "https://api.example.com");
  const ui = render(Home);
  await ui.settled();
  await ui.click("section[aria-label='Sign in'] button:nth-of-type(2)");
  expect(globalThis.localStorage.getItem("noite.runner-url")).toBeNull();
  expect(ui.text()).not.toContain("Forget remembered URL");
  ui.unmount();
});

test("a remembered project resource prefills the Project field", async () => {
  globalThis.localStorage.setItem("noite.runner-url", "https://api.example.com");
  globalThis.localStorage.setItem("noite.oauth-resource", "noite:project:demo");
  const ui = render(Home);
  await ui.settled();
  expect(ui.query<HTMLInputElement>("#signin-project")?.value).toBe("demo");
  ui.unmount();
});

test("an instance resource leaves the Project field empty", async () => {
  globalThis.localStorage.setItem("noite.runner-url", "https://api.example.com");
  globalThis.localStorage.setItem("noite.oauth-resource", "noite:instance");
  const ui = render(Home);
  await ui.settled();
  expect(ui.query<HTMLInputElement>("#signin-project")?.value).toBe("");
  ui.unmount();
});

test("disconnecting an operator bearer session clears RAM without calling /v2/pairing/revoke", async () => {
  const realFetch = globalThis.fetch;
  let called = false;
  globalThis.fetch = (async () => {
    called = true;
    return new Response("{}", { status: 404 });
  }) as unknown as typeof fetch;
  setSession(
    {
      expiresAt: null,
      grantId: "",
      kind: "operator-bearer",
      principalId: "",
      resource: null,
      runnerUrl: "https://noite-admin.outer.now",
      scope: "runner-enforced scopes",
      scopes: ["project:read", "instance:admin"],
    },
    "nt_operator_secret",
  );
  try {
    const ui = render(Home);
    await ui.settled();
    expect(ui.text()).toContain("Connected to https://noite-admin.outer.now");
    expect(ui.text()).toContain("Disconnect (clear token)");
    expect(ui.text()).not.toContain("Manage passkeys");
    await ui.click("section[aria-label='Signed in'] button");
    expect(called).toBe(false);
    expect(getSession()).toBeNull();
    ui.unmount();
  } finally {
    globalThis.fetch = realFetch;
    clearSession();
  }
});
