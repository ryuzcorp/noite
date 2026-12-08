import { afterEach, expect, test } from "bun:test";

import { render, renderHtml } from "ilha/test";

import Home from "./index.tsx";

test("the pairing page explains the trust model", async () => {
  const html = await renderHtml(() => <Home />, { markers: false, snapshot: false });
  expect(html).toContain("Pair with a runner");
  expect(html).toContain("Runner API origin");
  expect(html).toContain("lives in memory only");
  // The grant lives in memory only: no persistence copy anywhere.
  expect(html).not.toContain("localStorage");
  expect(html).not.toContain("sessionStorage");
});

afterEach(() => {
  globalThis.localStorage.clear();
});

test("a remembered runner URL prefills the form for one-click re-pair", async () => {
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
  await ui.click("section[aria-label='Connect'] button:nth-of-type(2)");
  expect(globalThis.localStorage.getItem("noite.runner-url")).toBeNull();
  expect(ui.text()).not.toContain("Forget remembered URL");
  ui.unmount();
});
