import { expect, test } from "bun:test";

import { renderHtml } from "ilha/test";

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
