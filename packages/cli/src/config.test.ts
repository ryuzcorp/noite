import { Effect } from "effect";
import { afterEach, beforeEach, describe, expect, test } from "vite-plus/test";

import {
  connection,
  resolveConnection,
  resolveSlug,
  sanitizeSlug,
} from "./config.js";

/** The environment each test starts from, restored afterwards: the resolution
 * under test reads `process.env`, so a stray NOITE_* on the machine would hide
 * a regression. */
let saved = { ...process.env };

/** Put one of the five fixed names back the way the test found it. */
const restore = (key: string, value: string | undefined): void => {
  if (value === undefined) {
    // oxlint-disable-next-line typescript/no-dynamic-delete -- `key` is one of the five fixed names restored below, one by one.
    delete process.env[key];

    return;
  }

  process.env[key] = value;
};

beforeEach(() => {
  saved = { ...process.env };
  delete process.env.GIT_PUBLIC_BASE;
  delete process.env.NOITE_API_KEY;
  delete process.env.NOITE_BASE;
  delete process.env.NOITE_GIT_TOKEN;
  delete process.env.NOITE_SLUG;
});

afterEach(() => {
  restore("GIT_PUBLIC_BASE", saved.GIT_PUBLIC_BASE);
  restore("NOITE_API_KEY", saved.NOITE_API_KEY);
  restore("NOITE_BASE", saved.NOITE_BASE);
  restore("NOITE_GIT_TOKEN", saved.NOITE_GIT_TOKEN);
  restore("NOITE_SLUG", saved.NOITE_SLUG);
  saved = {};
});

/** The flags a command parses, with everything unset. */
const flags = (overrides: Partial<Record<string, string>> = {}) => ({
  slug: "",
  token: "",
  url: "",
  ...overrides,
});

describe("resolveSlug", () => {
  test("prefers the flag, then NOITE_SLUG, then the repo name", () => {
    expect(resolveSlug("from-flag", "owner/from-repo")).toBe("from-flag");
    expect(resolveSlug("", "owner/from-repo")).toBe("from-repo");
    process.env.NOITE_SLUG = "From_Env";
    expect(resolveSlug("", "owner/from-repo")).toBe("from-env");
    expect(resolveSlug("", null)).toBe("from-env");
  });

  test("is empty without any of the three", () => {
    expect(resolveSlug("", null)).toBe("");
  });

  test("sanitizes to a slug", () => {
    expect(sanitizeSlug("My_App.v2")).toBe("my-app-v2");
  });
});

describe("connection", () => {
  test("resolves slug, token and the git base", async () => {
    const conn = await Effect.runPromise(
      connection(
        flags({ token: "k", url: "https://git.noite.now/" }),
        "owner/my-app"
      )
    );

    expect(conn).toEqual({
      gitBase: "https://git.noite.now",
      slug: "my-app",
      token: "k",
    });
  });

  test("falls back to NOITE_API_KEY and the dev git base", async () => {
    process.env.NOITE_API_KEY = "env-key";
    const conn = await Effect.runPromise(connection(flags({}), "o/app"));
    expect(conn.token).toBe("env-key");
    expect(conn.gitBase).toBe("http://git.noite.localhost:9080");
  });

  test("refuses a missing slug, a missing key and a malformed base", async () => {
    expect(
      await Effect.runPromise(
        Effect.flip(connection(flags({ token: "k" }), null))
      )
    ).toContain("slug required");
    expect(
      await Effect.runPromise(
        Effect.flip(connection(flags({ url: "not a url" }), "o/app"))
      )
    ).toContain("grant required");
    expect(
      await Effect.runPromise(
        Effect.flip(
          connection(flags({ token: "k", url: "not a url" }), "o/app")
        )
      )
    ).toContain("git base URL is malformed");
  });
});

describe("resolveConnection", () => {
  test("names the refusal instead of only carrying a message", () => {
    const noSlug = resolveConnection(flags({ token: "k" }), null);
    expect(noSlug._tag).toBe("Refused");

    if (noSlug._tag === "Refused") {
      expect(noSlug.error._tag).toBe("MissingSlug");
    }

    const noKey = resolveConnection(flags({ url: "not a url" }), "o/app");
    expect(noKey._tag).toBe("Refused");

    if (noKey._tag === "Refused") {
      expect(noKey.error._tag).toBe("MissingKey");
    }

    const badBase = resolveConnection(
      flags({ token: "k", url: "not a url" }),
      "o/app"
    );

    expect(badBase._tag).toBe("Refused");

    if (badBase._tag === "Refused") {
      expect(badBase.error).toEqual({
        _tag: "MalformedBase",
        gitBase: "not a url",
      });
    }
  });
});
