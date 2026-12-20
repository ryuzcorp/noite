import { expect, test } from "vite-plus/test";

import { signinClientKey } from "./rate-limit.ts";

test("sign-in rate-limit keys trust only the edge client IP header", () => {
  const request = (headers: Record<string, string>) =>
    new Request("https://app.noite.now/api/auth/signin", { method: "POST", headers });
  const first = signinClientKey(
    request({
      "cf-connecting-ip": "198.51.100.1",
      "x-forwarded-for": "198.51.100.2",
      "x-noite-client-ip": "203.0.113.9",
    }),
    { loopback: false },
  );
  const forged = signinClientKey(
    request({
      "cf-connecting-ip": "198.51.100.99",
      "x-forwarded-for": "198.51.100.88",
      "x-noite-client-ip": "203.0.113.9",
    }),
    { loopback: false },
  );
  expect(first).toBe("ip:203.0.113.9");
  expect(forged).toBe(first);
  expect(
    signinClientKey(request({ "x-noite-client-ip": "203.0.113.10" }), { loopback: false }),
  ).toBe("ip:203.0.113.10");
  expect(signinClientKey(request({}), { loopback: false })).toBeNull();
  expect(
    signinClientKey(request({ "x-noite-client-ip": "not-an-ip" }), { loopback: false }),
  ).toBeNull();
  expect(signinClientKey(request({}), { loopback: true })).toBe("local");
});
