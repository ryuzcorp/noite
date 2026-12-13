// Unit tests for the runner transport rules: URL fencing, SHA validation,
// the approve command shape, and the committed OpenAPI contract pin.

import { describe, expect, test } from "bun:test";

import { newVerifier, s256Challenge } from "./oauth.ts";
import {
  approveCommand,
  connectLoopbackGrant,
  exchangeCode,
  loopbackRunnerUrlError,
  newIdempotencyKey,
  normalizeApiBase,
  RunnerError,
  runnerUrlError,
  shaError,
} from "./runner.ts";
import { forgetRunner, loadRememberedRunner, loadRememberedScopes } from "./remembered.ts";
import { clearSession, getGrant, getSession, sessionGrantLabel } from "./session.ts";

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

describe("loopbackRunnerUrlError", () => {
  const cases: Array<[string, boolean]> = [
    ["http://localhost:8080", true],
    ["http://127.0.0.1:8080", true],
    ["http://[::1]:8080", true],
    ["http://api.noite.localhost:9080", true],
    ["https://localhost:8443", true],
    ["https://api.noite.now", false],
    ["https://runner.example", false],
    ["https://attacker.localhost.example.com", false],
    ["http://10.0.0.1:8080", false],
    ["http://localhost:8080/api", false],
    ["http://user@localhost:8080", false],
  ];
  for (const [raw, allowed] of cases) {
    test(JSON.stringify(raw), () => {
      const problem = loopbackRunnerUrlError(raw);
      expect(problem === null).toBe(allowed);
    });
  }
});

describe("connectLoopbackGrant", () => {
  test("refuses non-loopback URLs without touching fetch", async () => {
    const realFetch = globalThis.fetch;
    let called = false;
    globalThis.fetch = (async () => {
      called = true;
      return new Response("{}", { status: 200 });
    }) as unknown as typeof fetch;
    try {
      const error = await connectLoopbackGrant({
        grant: "nt_secret_loopback",
        runnerUrl: "https://api.noite.now",
      }).catch((e: unknown) => e);
      expect(called).toBe(false);
      expect(error).toBeInstanceOf(RunnerError);
      if (error instanceof RunnerError) {
        expect(error.status).toBe(400);
        expect(error.code).toBe("loopback_only");
      }
      expect(getSession()).toBeNull();
    } finally {
      globalThis.fetch = realFetch;
      clearSession();
    }
  });

  test("refuses blank or whitespace/control-char tokens without touching fetch", async () => {
    const realFetch = globalThis.fetch;
    let called = false;
    globalThis.fetch = (async () => {
      called = true;
      return new Response("{}", { status: 200 });
    }) as unknown as typeof fetch;
    try {
      for (const bad of ["", "   ", "nt_bad token", "nt_bad\r\nX-Inject: 1"]) {
        const error = await connectLoopbackGrant({
          grant: bad,
          runnerUrl: "http://localhost:8080",
        }).catch((e: unknown) => e);
        expect(called).toBe(false);
        expect(error).toBeInstanceOf(RunnerError);
        if (error instanceof RunnerError) {
          expect(error.code).toBe("invalid_grant");
        }
      }
      expect(getSession()).toBeNull();
    } finally {
      globalThis.fetch = realFetch;
      clearSession();
    }
  });

  test("refuses 401 or non-runner responses without storing a session", async () => {
    const realFetch = globalThis.fetch;
    try {
      globalThis.fetch = (async () =>
        new Response(JSON.stringify({ code: "unauthorized", message: "bad token" }), {
          status: 401,
        })) as unknown as typeof fetch;
      const unauth = await connectLoopbackGrant({
        grant: "nt_wrong",
        runnerUrl: "http://localhost:8080",
      }).catch((e: unknown) => e);
      expect(unauth).toBeInstanceOf(RunnerError);
      if (unauth instanceof RunnerError) {
        expect(unauth.status).toBe(401);
        expect(unauth.code).toBe("unauthorized");
      }
      expect(getSession()).toBeNull();

      globalThis.fetch = (async () =>
        new Response(JSON.stringify({ hello: "world" }), {
          status: 200,
        })) as unknown as typeof fetch;
      const badShape = await connectLoopbackGrant({
        grant: "nt_wrong",
        runnerUrl: "http://localhost:8080",
      }).catch((e: unknown) => e);
      expect(badShape).toBeInstanceOf(RunnerError);
      if (badShape instanceof RunnerError) {
        expect(badShape.status).toBe(502);
        expect(badShape.code).toBe("unexpected_response");
      }
      expect(getSession()).toBeNull();
    } finally {
      globalThis.fetch = realFetch;
      clearSession();
    }
  });

  test("verifies live against /v2/projects?limit=1 and stores bearer in memory only", async () => {
    const realFetch = globalThis.fetch;
    let seenUrl = "";
    let seenInit: RequestInit | undefined;
    globalThis.fetch = (async (url: string | URL | Request, init?: RequestInit) => {
      seenUrl = String(url);
      seenInit = init;
      return new Response(JSON.stringify({ projects: [] }), { status: 200 });
    }) as unknown as typeof fetch;
    globalThis.localStorage.clear();
    globalThis.sessionStorage.clear();
    try {
      await connectLoopbackGrant({
        grant: "  nt_secret_loopback  ",
        runnerUrl: "http://localhost:8080/",
      });
      expect(seenUrl).toBe("http://localhost:8080/v2/projects?limit=1");
      expect(seenInit?.method).toBe("GET");
      expect(new Headers(seenInit?.headers).get("authorization")).toBe("Bearer nt_secret_loopback");
      expect(seenInit?.redirect).toBe("error");
      expect(seenInit?.credentials).toBe("omit");
      expect(seenInit?.cache).toBe("no-store");

      const session = getSession();
      expect(session?.kind).toBe("operator-loopback");
      expect(session?.runnerUrl).toBe("http://localhost:8080");
      expect(session === null ? "" : sessionGrantLabel(session)).toBe("operator loopback grant");
      expect(getGrant()).toBe("nt_secret_loopback");

      // Neither the bearer nor the ephemeral loopback URL touches browser storage.
      expect(globalThis.localStorage.length).toBe(0);
      expect(globalThis.sessionStorage.length).toBe(0);
    } finally {
      globalThis.fetch = realFetch;
      clearSession();
      globalThis.localStorage.clear();
      globalThis.sessionStorage.clear();
    }
  });
});
