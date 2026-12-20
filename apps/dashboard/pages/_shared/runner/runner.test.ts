// Pure transport helpers for the same-origin console proxy client.

import { afterEach, expect, test } from "vite-plus/test";

import { newIdempotencyKey, shaError } from "../../_deployments/client.ts";
import { proxyUrl, retryAfterMs, RunnerError } from "./transport.ts";

const realFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = realFetch;
});

test("proxyUrl maps /api/v1 paths onto the instance proxy base", () => {
  expect(proxyUrl("/api/i/inst-1", "/api/v1/projects?limit=5")).toBe(
    "/api/i/inst-1/projects?limit=5",
  );
  expect(proxyUrl("/api/i/inst-1/", "/api/v1")).toBe("/api/i/inst-1");
  expect(proxyUrl("/api/i/inst-1", "/events/stream")).toBe("/api/i/inst-1/events/stream");
});

test("shaError accepts only a full 40-char lowercase hex SHA", () => {
  expect(shaError("a".repeat(40))).toBeNull();
  expect(shaError("A".repeat(40))).not.toBeNull();
  expect(shaError("abc")).not.toBeNull();
  expect(shaError("")).not.toBeNull();
});

test("idempotency keys are unique UUIDs", () => {
  const keys = new Set([newIdempotencyKey(), newIdempotencyKey(), newIdempotencyKey()]);
  expect(keys.size).toBe(3);
  for (const key of keys) {
    expect(key).toMatch(/^[0-9a-f-]{36}$/);
  }
});

test("retryAfterMs parses seconds and HTTP dates", () => {
  expect(retryAfterMs("5")).toBe(5000);
  expect(retryAfterMs(null)).toBeNull();
  expect(retryAfterMs("")).toBeNull();
  expect(retryAfterMs("not a date")).toBeNull();
  const future = new Date(Date.now() + 10_000).toUTCString();
  expect(retryAfterMs(future)).toBeGreaterThan(0);
});

test("RunnerError carries status, code, and retry delay", () => {
  const error = new RunnerError(503, "transfer_busy", "busy", 1200);
  expect(error.name).toBe("RunnerError");
  expect(error.status).toBe(503);
  expect(error.code).toBe("transfer_busy");
  expect(error.retryAfterMs).toBe(1200);
});
