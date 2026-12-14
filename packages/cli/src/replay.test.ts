import { Effect } from "effect";
import { describe, expect, test } from "vite-plus/test";

import { v2Post } from "./farol-projects.js";
import type { FetchFn } from "./farol-projects.js";
import {
  parseFixtureRefs,
  parsePairs,
  replayDiffPath,
  replayDisplayPath,
  replayPath,
  replayRunPath,
  schemaDumpPath,
  splitPair,
} from "./replay.js";

const CONNECTION = {
  grant: "grant-secret",
  runnerUrl: "https://runner.example",
};

const textResponse = (status: number, body: string): Response =>
  new Response(body, { status });

/** What the recording stub saw, reset by each test that reads it. */
interface SentRequest {
  auth: string;
  contentType: string;
  method: string;
  url: string;
  body: string;
}

const sent: SentRequest = {
  auth: "",
  contentType: "",
  method: "",
  url: "",
  body: "",
};

const resetSent = (): void => {
  sent.auth = "";
  sent.contentType = "";
  sent.method = "";
  sent.url = "";
  sent.body = "";
};

const recordingFetch: FetchFn = (input, init) => {
  sent.url = input;
  sent.auth = init?.headers?.authorization ?? "";
  sent.contentType = init?.headers?.["content-type"] ?? "";
  sent.method = init?.method ?? "";
  sent.body = init?.body ?? "";

  return Promise.resolve(textResponse(200, JSON.stringify({ replayId: "r1" })));
};

const refused: FetchFn = () =>
  Promise.resolve(
    textResponse(
      401,
      JSON.stringify({
        code: "unauthorized",
        message: "Valid runner grant required",
      })
    )
  );

describe("replay paths", () => {
  test("run posts to the collection", () => {
    expect(replayRunPath()).toBe("/api/v1/replays");
  });

  test("status and diff escape the id", () => {
    expect(replayPath("r/1")).toBe("/api/v1/replays/r%2F1");
    expect(replayDiffPath("r/1")).toBe("/api/v1/replays/r%2F1/diff");
  });

  test("schema dump names the project and optional database", () => {
    expect(schemaDumpPath("p1", "")).toBe("/api/v1/projects/p1/d1/schema");
    expect(schemaDumpPath("p1", "DB")).toBe(
      "/api/v1/projects/p1/d1/schema?database=DB"
    );
  });
});

describe("splitPair", () => {
  test("keeps = inside the value", () => {
    expect(splitPair("a=b=c", "--env")).toEqual(["a", "b=c"]);
  });

  test("refuses a bare key and an empty value", () => {
    expect(() => splitPair("bare", "--env")).toThrow("KEY=value");
    expect(() => splitPair("=v", "--env")).toThrow("KEY=value");
    expect(() => splitPair("k=", "--env")).toThrow("KEY=value");
  });
});

describe("parsePairs", () => {
  test("empty items parse to an empty object", () => {
    expect(parsePairs([], "--env")).toEqual({});
    expect(parsePairs(["  , "], "--env")).toEqual({});
  });

  test("later items win", () => {
    expect(parsePairs(["a=1,b=2", "a=3"], "--env")).toEqual({
      a: "3",
      b: "2",
    });
  });
});

describe("parseFixtureRefs", () => {
  test("empty items parse to no refs", () => {
    expect(parseFixtureRefs([])).toEqual([]);
  });

  test("splits comma-separated binding=path pairs", () => {
    expect(parseFixtureRefs(["DB=a.sql,LOG=b.sql"])).toEqual([
      ["DB", "a.sql"],
      ["LOG", "b.sql"],
    ]);
  });
});

describe("v2Post", () => {
  test("posts JSON with the bearer and content type", async () => {
    resetSent();

    const data = await Effect.runPromise(
      v2Post<{ replayId: string }>(
        CONNECTION,
        "/api/v1/replays",
        { projectId: "p1" },
        recordingFetch
      )
    );

    expect(data).toEqual({ replayId: "r1" });
    expect(sent.url).toBe("https://runner.example/api/v1/replays");
    expect(sent.method).toBe("POST");
    expect(sent.auth).toBe("Bearer grant-secret");
    expect(sent.contentType).toBe("application/json");
    expect(JSON.parse(sent.body)).toEqual({ projectId: "p1" });
  });

  test("a 401 names the grant refusal", async () => {
    const error = await Effect.runPromise(
      Effect.flip(v2Post(CONNECTION, "/api/v1/replays", {}, refused))
    );

    expect(String(error)).toContain("grant refused by the runner (401)");
  });
});

describe("replay display path", () => {
  test("display hangs off the run", () => {
    expect(replayDisplayPath("r/1")).toBe("/api/v1/replays/r%2F1/display");
  });
});
