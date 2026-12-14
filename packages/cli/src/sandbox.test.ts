import { Effect } from "effect";
import { describe, expect, test } from "vite-plus/test";

import type { FetchFn } from "./farol-projects.js";
import { v2Delete } from "./farol-projects.js";
import {
  sandboxClosePath,
  sandboxExecPath,
  sandboxExecPollPath,
  sandboxOpenPath,
  sandboxPath,
  sandboxPortPath,
  sandboxPortsPath,
} from "./sandbox.js";

const CONNECTION = {
  grant: "grant-secret",
  runnerUrl: "https://runner.example",
};

const textResponse = (status: number, body: string): Response =>
  new Response(body, { status });

/** What the recording stub saw, reset by each test that reads it. */
interface SentRequest {
  auth: string;
  method: string;
  url: string;
  body: string;
}

const sent: SentRequest = {
  auth: "",
  method: "",
  url: "",
  body: "",
};

const resetSent = (): void => {
  sent.auth = "";
  sent.method = "";
  sent.url = "";
  sent.body = "";
};

const recordingFetch: FetchFn = (input, init) => {
  sent.url = input;
  sent.auth = init?.headers?.authorization ?? "";
  sent.method = init?.method ?? "";
  sent.body = init?.body ?? "";

  return Promise.resolve(textResponse(200, JSON.stringify({ ok: true })));
};

const redirectingFetch: FetchFn = () => Promise.resolve(textResponse(302, ""));

const forbiddenFetch: FetchFn = () =>
  Promise.resolve(textResponse(403, "forbidden"));

describe("sandbox paths", () => {
  test("open posts to the project collection", () => {
    expect(sandboxOpenPath("p1")).toBe("/api/v1/projects/p1/sandboxes");
  });

  test("ids are escaped in every segment", () => {
    expect(sandboxPath("p/1", "s/2")).toBe(
      "/api/v1/projects/p%2F1/sandboxes/s%2F2"
    );
    expect(sandboxClosePath("p/1", "s/2")).toBe(
      "/api/v1/projects/p%2F1/sandboxes/s%2F2/close"
    );
    expect(sandboxExecPath("p/1", "s/2")).toBe(
      "/api/v1/projects/p%2F1/sandboxes/s%2F2/exec"
    );
  });

  test("exec poll and ports name the nested ids", () => {
    expect(sandboxExecPollPath("p1", "s1", "e/1")).toBe(
      "/api/v1/projects/p1/sandboxes/s1/execs/e%2F1"
    );
    expect(sandboxPortsPath("p1", "s1")).toBe(
      "/api/v1/projects/p1/sandboxes/s1/ports"
    );
    expect(sandboxPortPath("p1", "s1", "3000")).toBe(
      "/api/v1/projects/p1/sandboxes/s1/ports/3000"
    );
  });
});

describe("v2Delete", () => {
  test("deletes with the bearer and refuses redirects", async () => {
    resetSent();

    const data = await Effect.runPromise(
      v2Delete<{ ok: boolean }>(
        CONNECTION,
        "/api/v1/projects/p1/sandboxes/s1/ports/3000",
        recordingFetch
      )
    );

    expect(data).toEqual({ ok: true });
    expect(sent.url).toBe(
      "https://runner.example/api/v1/projects/p1/sandboxes/s1/ports/3000"
    );
    expect(sent.auth).toBe("Bearer grant-secret");
    expect(sent.method).toBe("DELETE");
  });

  test("a redirect never carries the bearer onward", async () => {
    const error = await Effect.runPromise(
      Effect.flip(
        v2Delete(CONNECTION, "/api/v1/projects/p/sandboxes", redirectingFetch)
      )
    );

    expect(error.message).toMatch("refusing to follow a redirect");
  });

  test("a refused grant surfaces the status", async () => {
    const error = await Effect.runPromise(
      Effect.flip(
        v2Delete(CONNECTION, "/api/v1/projects/p/sandboxes", forbiddenFetch)
      )
    );

    expect(error.message).toMatch("runner answered 403");
  });
});
