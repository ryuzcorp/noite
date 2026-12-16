// The global security-headers middleware must not overwrite a CSP a route
// handler already set (the proxy always sets its sandbox CSP).

import { expect, test } from "vite-plus/test";

import securityHeaders from "../../../middleware/00.security-headers.ts";

test("keeps a handler-set CSP and applies the default one when absent", async () => {
  const proxied = new Response("ok", {
    headers: { "content-security-policy": "sandbox; default-src 'none'" },
  });
  const proxiedContext = { res: proxied, req: { url: "https://app.noite.now/api/i/x" } };
  await securityHeaders(proxiedContext as never, async () => {});
  expect(proxied.headers.get("content-security-policy")).toBe("sandbox; default-src 'none'");
  expect(proxied.headers.get("x-content-type-options")).toBe("nosniff");

  const page = new Response("ok");
  const pageContext = { res: page, req: { url: "https://app.noite.now/" } };
  await securityHeaders(pageContext as never, async () => {});
  expect(page.headers.get("content-security-policy")).toBe("frame-ancestors 'self'");
});
