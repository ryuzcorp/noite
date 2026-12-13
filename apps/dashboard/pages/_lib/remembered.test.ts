// The remembered runner URL is origin-only convenience state: it must
// round-trip through storage, and storage failures must read as empty.

import { describe, expect, test } from "vite-plus/test";

import {
  forgetRunner,
  loadRememberedResource,
  loadRememberedRunner,
  loadRememberedScopes,
  REMEMBERED_RESOURCE_KEY,
  REMEMBERED_RUNNER_KEY,
  REMEMBERED_SCOPES_KEY,
  rememberPairing,
} from "./remembered.ts";

function fakeStore(initial: Record<string, string> = {}): Storage {
  const data = new Map(Object.entries(initial));
  return {
    getItem: (key: string) => data.get(key) ?? null,
    removeItem: (key: string) => {
      data.delete(key);
    },
    setItem: (key: string, value: string) => {
      data.set(key, value);
    },
  } as Storage;
}

describe("remembered runner URL", () => {
  test("empty storage reads as nothing remembered", () => {
    const store = fakeStore();
    expect(loadRememberedRunner(store)).toBeNull();
    expect(loadRememberedScopes(store)).toEqual([]);
  });

  test("a pairing round-trips its origin and scopes", () => {
    const store = fakeStore();
    rememberPairing(
      "https://api.example.com",
      ["project:read", "project:data:read"],
      undefined,
      store,
    );
    expect(loadRememberedRunner(store)).toBe("https://api.example.com");
    expect(loadRememberedScopes(store)).toEqual(["project:read", "project:data:read"]);
    expect(store.getItem(REMEMBERED_RUNNER_KEY)).toBe("https://api.example.com");
    expect(store.getItem(REMEMBERED_SCOPES_KEY)).toBe("project:read project:data:read");
  });

  test("forgetting drops both keys", () => {
    const store = fakeStore();
    rememberPairing("https://api.example.com", ["project:read"], undefined, store);
    forgetRunner(store);
    expect(loadRememberedRunner(store)).toBeNull();
    expect(loadRememberedScopes(store)).toEqual([]);
  });

  test("a null store reads empty and writes nothing", () => {
    expect(loadRememberedRunner(null)).toBeNull();
    expect(loadRememberedScopes(null)).toEqual([]);
    rememberPairing("https://api.example.com", ["project:read"], undefined, null);
    forgetRunner(null);
  });

  test("scope parsing tolerates extra whitespace", () => {
    const store = fakeStore({ [REMEMBERED_SCOPES_KEY]: "  project:read   project:deploy " });
    expect(loadRememberedScopes(store)).toEqual(["project:read", "project:deploy"]);
    expect(loadRememberedRunner(fakeStore({ [REMEMBERED_RUNNER_KEY]: "   " }))).toBeNull();
  });
  test("a throwing store never throws back", () => {
    const bad = {
      getItem: () => {
        throw new Error("denied");
      },
      removeItem: () => {
        throw new Error("denied");
      },
      setItem: () => {
        throw new Error("denied");
      },
    } as unknown as Storage;
    expect(loadRememberedRunner(bad)).toBeNull();
    expect(loadRememberedScopes(bad)).toEqual([]);
    rememberPairing("https://api.example.com", [], undefined, bad);
    forgetRunner(bad);
  });
});

describe("remembered authorize resource", () => {
  test("absent entries default to the instance resource", () => {
    expect(loadRememberedResource(fakeStore())).toBe("noite:instance");
    expect(loadRememberedResource(null)).toBe("noite:instance");
  });

  test("a sign-in round-trips its resource; forgetting drops it", () => {
    const store = fakeStore();
    rememberPairing("https://api.example.com", ["project:read"], "noite:project:abc", store);
    expect(loadRememberedResource(store)).toBe("noite:project:abc");
    expect(store.getItem(REMEMBERED_RESOURCE_KEY)).toBe("noite:project:abc");
    forgetRunner(store);
    expect(loadRememberedResource(store)).toBe("noite:instance");
  });
});
