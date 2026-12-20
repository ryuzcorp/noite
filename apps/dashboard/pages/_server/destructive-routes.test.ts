import { expect, test } from "vite-plus/test";

import { FRESH_AUTH_ROUTES, isFreshAuthRequired } from "./destructive-routes.ts";

test("gated list covers the destructive runner routes and ignores others", () => {
  expect(FRESH_AUTH_ROUTES).toHaveLength(10);
  for (const route of FRESH_AUTH_ROUTES) {
    const concrete = route.pattern.replace(":id", "abc-123");
    expect(isFreshAuthRequired(route.method, concrete)).toBe(true);
    expect(isFreshAuthRequired(route.method.toLowerCase(), `/api/v1${concrete}/`)).toBe(true);
    expect(isFreshAuthRequired("GET", concrete)).toBe(false);
  }
  expect(isFreshAuthRequired("DELETE", "/projects/p1/env")).toBe(false);
  expect(isFreshAuthRequired("DELETE", "/members")).toBe(false);
  expect(isFreshAuthRequired("POST", "/projects/p1/env")).toBe(false);
  expect(isFreshAuthRequired("POST", "/invites/extra")).toBe(false);
});
