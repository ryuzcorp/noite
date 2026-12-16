import { afterEach, expect, test } from "vite-plus/test";
import { renderHtml } from "ilha/test";

import Instances from "./instances.tsx";

const realFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = realFetch;
  window.history.replaceState({}, "", "/");
});

test("connect errors use fixed copy and ignore reflected query text", async () => {
  window.history.replaceState(
    {},
    "",
    "/instances?connect_error=state_mismatch&connect_message=%3Cimg%20src%3Dx%20onerror%3Dalert(1)%3E&retry_url=https%3A%2F%2Fevil.example&retry_name=Evil",
  );
  globalThis.fetch = (async () =>
    Response.json({
      user: { id: "u1", name: "Ada", email: "ada@example.com" },
      instances: [],
      currentInstanceId: null,
    })) as unknown as typeof fetch;
  const html = await renderHtml(() => <Instances />, { markers: false, snapshot: false });
  expect(html).toContain("The connect reply was not for this request. Start again.");
  expect(html).not.toContain("onerror");
  expect(html).not.toContain("evil.example");
  expect(html).not.toContain("Evil");
});
