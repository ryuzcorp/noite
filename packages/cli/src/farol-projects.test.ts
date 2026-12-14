import { Effect } from "effect";
import { describe, expect, test } from "vite-plus/test";

import {
  deploymentLogPath,
  deploymentPath,
  deployTriggerPath,
  projectPath,
  projectsPath,
  resolveGrant,
  rollbackPath,
  syncStatusPath,
  resolveRunnerUrl,
  runnerUrlError,
  v2Connection,
  v2Get,
} from "./farol-projects.js";
import type { FetchFn } from "./farol-projects.js";

const CONNECTION = {
  grant: "grant-secret",
  runnerUrl: "https://runner.example",
};

const textResponse = (status: number, body: string): Response =>
  new Response(body, { status });

/** What the recording stub saw, reset by each test that reads it. */
interface SentRequest {
  auth: string;
  redirect: "manual" | undefined;
  url: string;
}

const sent: SentRequest = { auth: "", redirect: undefined, url: "" };

const resetSent = (): void => {
  sent.auth = "";
  sent.redirect = undefined;
  sent.url = "";
};

const recordingFetch: FetchFn = (input, init) => {
  sent.url = input;
  sent.auth = init?.headers?.authorization ?? "";
  sent.redirect = init?.redirect;

  return Promise.resolve(textResponse(200, JSON.stringify({ id: "p1" })));
};

const refusedKey: FetchFn = () =>
  Promise.resolve(
    textResponse(
      401,
      JSON.stringify({
        code: "unauthorized",
        message: "Valid runner grant required",
      })
    )
  );

const missingProject: FetchFn = () =>
  Promise.resolve(
    textResponse(404, JSON.stringify({ message: "project not found" }))
  );

const serverError: FetchFn = () => Promise.resolve(textResponse(500, "boom"));

const brokenTransport: FetchFn = () =>
  Promise.reject(new Error("connection refused"));

const nonJson: FetchFn = () => Promise.resolve(textResponse(200, "not json{{"));

const redirecting: FetchFn = () =>
  Promise.resolve(textResponse(307, "redirect"));

describe("resolveRunnerUrl", () => {
  test("flag wins, trailing slashes are stripped", () => {
    expect(
      resolveRunnerUrl("https://r.example///", {
        NOITE_RUNNER_URL: "https://env.example",
      })
    ).toBe("https://r.example");
  });

  test("falls back to NOITE_RUNNER_URL, empty when unset", () => {
    expect(
      resolveRunnerUrl("", { NOITE_RUNNER_URL: "https://env.example/" })
    ).toBe("https://env.example");
    expect(resolveRunnerUrl("", {})).toBe("");
  });
});

describe("resolveGrant", () => {
  test("reads NOITE_GRANT only, with no legacy aliases", () => {
    expect(resolveGrant({ NOITE_GRANT: "grant-secret" })).toBe("grant-secret");
    expect(resolveGrant({ NOITE_API_KEY: "legacy" })).toBe("");
    expect(resolveGrant({})).toBe("");
  });
});

describe("runnerUrlError", () => {
  test("accepts https and exact loopback http", () => {
    expect(runnerUrlError("https://runner.example")).toBe(null);
    expect(runnerUrlError("http://localhost:8080")).toBe(null);
    expect(runnerUrlError("http://127.0.0.1:8080")).toBe(null);
    expect(runnerUrlError("http://[::1]:8080")).toBe(null);
  });

  test("rejects plain http, credentials, query, fragment and garbage", () => {
    expect(runnerUrlError("http://runner.example")).toBe(
      "runner URL must be https (plain http is loopback-only)"
    );
    expect(runnerUrlError("https://user:pass@runner.example")).toBe(
      "runner URL must not contain credentials"
    );
    expect(runnerUrlError("https://runner.example/?next=1")).toBe(
      "runner URL must not contain a query or fragment"
    );
    expect(runnerUrlError("https://runner.example/#frag")).toBe(
      "runner URL must not contain a query or fragment"
    );
    expect(runnerUrlError("not a url")).toBe(
      "runner URL is malformed: not a url"
    );
  });
});

describe("v2Connection", () => {
  test("needs a URL, a safe scheme, and a grant", async () => {
    const savedGrant = process.env.NOITE_GRANT;
    const savedUrl = process.env.NOITE_RUNNER_URL;

    try {
      delete process.env.NOITE_GRANT;
      delete process.env.NOITE_RUNNER_URL;

      const missing = await Effect.runPromise(
        v2Connection({ runnerUrl: "" }).pipe(Effect.flip)
      );

      expect(missing).toBe(
        "runner URL required: --runner-url or NOITE_RUNNER_URL"
      );

      const insecure = await Effect.runPromise(
        v2Connection({ runnerUrl: "http://runner.example" }).pipe(Effect.flip)
      );

      expect(insecure).toBe(
        "runner URL must be https (plain http is loopback-only)"
      );

      process.env.NOITE_GRANT = "grant-secret";

      const ok = await Effect.runPromise(
        v2Connection({ runnerUrl: "https://runner.example/" })
      );

      expect(ok).toEqual({
        grant: "grant-secret",
        runnerUrl: "https://runner.example",
      });

      delete process.env.NOITE_GRANT;

      const keyless = await Effect.runPromise(
        v2Connection({ runnerUrl: "https://runner.example" }).pipe(Effect.flip)
      );

      expect(keyless).toBe("grant required: NOITE_GRANT (never as a flag)");
    } finally {
      if (savedGrant === undefined) {
        delete process.env.NOITE_GRANT;
      } else {
        process.env.NOITE_GRANT = savedGrant;
      }

      if (savedUrl === undefined) {
        delete process.env.NOITE_RUNNER_URL;
      } else {
        process.env.NOITE_RUNNER_URL = savedUrl;
      }
    }
  });
});

describe("paths", () => {
  test("projectsPath omits empty params and validates limit", () => {
    expect(projectsPath({ cursor: "", limit: "" })).toBe("/api/v1/projects");
    expect(projectsPath({ cursor: "b", limit: "10" })).toBe(
      "/api/v1/projects?cursor=b&limit=10"
    );
    expect(() => projectsPath({ cursor: "", limit: "0" })).toThrow(
      "--limit must be an integer 1-100"
    );
    expect(() => projectsPath({ cursor: "", limit: "101" })).toThrow(
      "--limit must be an integer 1-100"
    );
    expect(() => projectsPath({ cursor: "", limit: "many" })).toThrow(
      "--limit must be an integer 1-100"
    );
  });

  test("ids are URL-encoded", () => {
    expect(projectPath("a/b")).toBe("/api/v1/projects/a%2Fb");
    expect(deploymentPath("p", "d/x")).toBe(
      "/api/v1/projects/p/deployments/d%2Fx"
    );
    expect(deploymentLogPath("p", "d")).toBe(
      "/api/v1/projects/p/deployments/d/log"
    );
  });

  test("deploy, rollback and sync-status name the project route", () => {
    expect(deployTriggerPath("p1")).toBe("/api/v1/projects/p1/deployments");
    expect(deployTriggerPath("a/b")).toBe("/api/v1/projects/a%2Fb/deployments");
    expect(rollbackPath("p1")).toBe("/api/v1/projects/p1/rollback");
    expect(syncStatusPath("p1")).toBe("/api/v1/projects/p1/sync-status");
  });

  test("status and log reads address target attempt ids opaquely", () => {
    const attempt = "9f3a2c1e-0000-4000-8000-000000000000";
    expect(deploymentPath("p1", attempt)).toBe(
      `/api/v1/projects/p1/deployments/${attempt}`
    );
    expect(deploymentLogPath("p1", attempt)).toBe(
      `/api/v1/projects/p1/deployments/${attempt}/log`
    );
  });
});

describe("v2Get", () => {
  test("sends the bearer in the header, never in the URL, and never follows redirects", async () => {
    resetSent();

    const data = await Effect.runPromise(
      v2Get<{ id: string }>(
        CONNECTION,
        "/api/v1/projects/p1",
        recordingFetch,
        1000
      )
    );

    expect(data).toEqual({ id: "p1" });
    expect(sent.url).toBe("https://runner.example/api/v1/projects/p1");
    expect(sent.auth).toBe("Bearer grant-secret");
    expect(sent.url).not.toContain("grant-secret");
    expect(sent.redirect).toBe("manual");
  });

  test("a redirect is refused instead of followed with the bearer", async () => {
    const failure = await Effect.runPromise(
      v2Get(CONNECTION, "/api/v1/projects", redirecting, 1000).pipe(Effect.flip)
    );

    expect(failure.message).toBe(
      "runner redirected (307): refusing to follow a redirect with a bearer"
    );
    expect(failure.message).not.toContain("grant-secret");
  });

  test("a 401 names the grant env, never the bearer", async () => {
    const failure = await Effect.runPromise(
      v2Get(CONNECTION, "/api/v1/projects", refusedKey, 1000).pipe(Effect.flip)
    );

    expect(failure.message).toBe(
      "grant refused by the runner (401): Valid runner grant required"
    );
    expect(failure.message).not.toContain("grant-secret");
  });

  test("a 404 and a 500 carry the runner's message, not the token", async () => {
    const missing = await Effect.runPromise(
      v2Get(CONNECTION, "/api/v1/projects/nope", missingProject, 1000).pipe(
        Effect.flip
      )
    );

    expect(missing.message).toBe("not found: project not found");
    expect(missing.message).not.toContain("grant-secret");

    const failed = await Effect.runPromise(
      v2Get(CONNECTION, "/api/v1/projects", serverError, 1000).pipe(Effect.flip)
    );

    expect(failed.message).toBe("runner answered 500: boom");
    expect(failed.message).not.toContain("grant-secret");
  });

  test("transport failures name the origin, never the bearer", async () => {
    const failure = await Effect.runPromise(
      v2Get(CONNECTION, "/api/v1/projects", brokenTransport, 1000).pipe(
        Effect.flip
      )
    );

    expect(failure.message).toContain("https://runner.example");
    expect(failure.message).not.toContain("grant-secret");
  });

  test("non-JSON success is an explicit error", async () => {
    const failure = await Effect.runPromise(
      v2Get(CONNECTION, "/api/v1/projects", nonJson, 1000).pipe(Effect.flip)
    );

    expect(failure.message).toBe(
      "runner answered non-JSON on /api/v1/projects"
    );
  });
});
