// Unit tests for the runner transport rules: URL fencing, SHA validation,
// the approve command shape, and the committed OpenAPI contract pin.

import { describe, expect, test } from "bun:test";

import { newVerifier, s256Challenge } from "./oauth.ts";
import {
  approveCommand,
  exchangeCode,
  newIdempotencyKey,
  normalizeApiBase,
  RunnerError,
  runnerUrlError,
  shaError,
} from "./runner.ts";
import { forgetRunner, loadRememberedRunner, loadRememberedScopes } from "./remembered.ts";
import { clearSession, getGrant } from "./session.ts";

describe("runnerUrlError", () => {
  const cases: Array<[string, string | null]> = [
    ["https://runner.example", null],
    ["https://runner.example:8443", null],
    ["https://runner.example/", null],
    ["http://localhost:3000", null],
    ["http://127.0.0.1:8080", null],
    ["http://[::1]:8080", null],
    ["http://api.noite.localhost:9080", null],
    [
      "http://attacker.localhost.example.com",
      "Runner URL must be https (plain http is loopback-only).",
    ],
    ["http://example.com", "Runner URL must be https (plain http is loopback-only)."],
    ["https://user@runner.example", "Runner URL must not contain credentials."],
    ["https://runner.example/api", "Enter the runner origin only, without a path."],
    ["https://runner.example?v=1", "Runner URL must not contain a query or fragment."],
    ["not a url", "Runner URL is not a valid URL: not a url"],
  ];
  for (const [raw, expected] of cases) {
    test(JSON.stringify(raw), () => {
      expect(runnerUrlError(raw)).toBe(expected);
      if (expected === null) {
        expect(normalizeApiBase(raw)).toBe(new URL(raw).origin);
      } else {
        expect(() => normalizeApiBase(raw)).toThrow(RunnerError);
      }
    });
  }
});

describe("shaError", () => {
  test("accepts a 40-char lowercase hex SHA, rejects the rest", () => {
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
});

describe("PKCE", () => {
  test("verifier and challenge follow RFC 7636", async () => {
    const verifier = newVerifier();
    expect(verifier.length).toBeGreaterThanOrEqual(43);
    expect(verifier.length).toBeLessThanOrEqual(128);
    expect(verifier).toMatch(/^[A-Za-z0-9_-]+$/);
    const challenge = await s256Challenge(verifier);
    expect(challenge).toMatch(/^[A-Za-z0-9_-]{43}$/);
  });

  test("the approve command pins scopes and the challenge", () => {
    const command = approveCommand(
      "challenge-abc",
      ["project:read", "project:deploy"],
      "proj_01-abc",
    );
    expect(command).toContain("--challenge challenge-abc");
    expect(command).toContain("--scope project:read");
    expect(command).toContain("--scope project:deploy");
    expect(command).toContain("--project proj_01-abc");
    expect(command).toContain("noite-runner admin approve create");
  });

  test("the approve command drops a hostile project id instead of quoting it", () => {
    for (const hostile of ["a; rm -rf /", "$(evil)", "a`b`", "a\n--principal x", "a b"]) {
      const command = approveCommand("challenge-abc", ["project:read"], hostile);
      expect(command).not.toContain("--project");
      // Never widened to an instance grant: the command lacks a resource and the runner refuses it.
      expect(command).not.toContain("--instance");
      expect(command).not.toContain(hostile);
      expect(command).toContain("--challenge challenge-abc");
    }
  });

  test("no project picked asks for an instance grant", () => {
    for (const blank of [undefined, "", "  "]) {
      const command = approveCommand("challenge-abc", ["project:read"], blank);
      expect(command).toContain("--instance");
      expect(command).not.toContain("--project");
    }
  });
});

describe("exchangeCode", () => {
  test("a successful exchange remembers the URL, never the bearer", async () => {
    const realFetch = globalThis.fetch;
    globalThis.fetch = (async () =>
      new Response(
        JSON.stringify({
          access_token: "nt_secret_bearer",
          expires_at: null,
          grant_id: "grant-1",
          principal_id: "principal-1",
          scope: "project:read project:data:read",
        }),
        { status: 200 },
      )) as unknown as typeof fetch;
    try {
      await exchangeCode({
        code: "ap_one_use",
        runnerUrl: "https://api.example.com",
        verifier: "verifier",
      });
      expect(loadRememberedRunner()).toBe("https://api.example.com");
      expect(loadRememberedScopes()).toEqual(["project:read", "project:data:read"]);
      // The bearer is in memory only: no stored value may carry it.
      expect(getGrant()).toBe("nt_secret_bearer");
      for (let i = 0; i < globalThis.localStorage.length; i++) {
        const key = globalThis.localStorage.key(i);
        expect(key === null ? "" : (globalThis.localStorage.getItem(key) ?? "")).not.toContain(
          "nt_secret_bearer",
        );
      }
    } finally {
      globalThis.fetch = realFetch;
      clearSession();
      forgetRunner();
    }
  });
});
