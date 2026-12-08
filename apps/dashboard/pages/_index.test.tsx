import { afterEach, expect, test } from "bun:test";

import { render, renderHtml } from "ilha/test";

import Home from "./index.tsx";

test("the sign-in page explains the trust model", async () => {
  const html = await renderHtml(() => <Home />, { markers: false, snapshot: false });
  expect(html).toContain("Sign in with a passkey");
  expect(html).toContain("Runner API origin");
  expect(html).toContain("lives in memory only");
  // The token lives in memory only: no persistence copy anywhere in markup.
  expect(html).not.toContain("localStorage");
  expect(html).not.toContain("sessionStorage");
  // The headless path stays discoverable behind the collapsed section.
  expect(html).toContain("headless break-glass pairing");
});

afterEach(() => {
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
