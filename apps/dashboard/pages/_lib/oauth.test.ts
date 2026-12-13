// Unit tests for the OAuth pure core: client selection, discovery
// validation, authorize building, callback validation, and the no-loop
// guards. No DOM, no fetch, no atoms: every test builds its inputs inline.

import { describe, expect, test } from "vite-plus/test";

import {
  buildAuthorizeUrl,
  callbackDescriptionFor,
  callbackTitleFor,
  clientIdFor,
  clearSilentFailed,
  DISCOVERY_PATH,
  newOAuthState,
  noteSilentFailed,
  parseMetadata,
  projectIdFromResource,
  redirectUriFor,
  ROUNDTRIP_KEY,
  saveRoundtrip,
  SILENT_FAILED_AT_KEY,
  silentAllowed,
  storageHoldsToken,
  takeRoundtrip,
  validateCallback,
  type Roundtrip,
} from "./oauth.ts";

function memoryStore(entries: Record<string, string> = {}): Storage {
  const map = new Map(Object.entries(entries));
  return {
    length: map.size,
    key: (i: number) => [...map.keys()][i] ?? null,
    getItem: (k: string) => map.get(k) ?? null,
    setItem: (k: string, v: string) => void map.set(k, v),
    removeItem: (k: string) => void map.delete(k),
    clear: () => map.clear(),
  } as Storage;
}

const ROUNDTRIP: Roundtrip = {
  state: "state-123",
  verifier: "verifier-abc",
  runnerOrigin: "https://api.example.com",
  authorizationEndpoint: "https://api.example.com/oauth/authorize",
  tokenEndpoint: "https://api.example.com/oauth/token",
  redirectUri: "https://app.noite.now/oauth/callback",
  clientId: "https://app.noite.now/oauth/client.json",
  returnTo: "/projects",
  scopes: "project:read",
  resource: "noite:instance",
  silent: false,
};

describe("clientIdFor", () => {
  test("the prod origin sends the pre-known bare client id", () => {
    expect(clientIdFor("https://app.noite.now")).toBe("https://app.noite.now");
  });

  test("custom https origins self-host their own document", () => {
    expect(clientIdFor("https://dash.example.com")).toBe(
      "https://dash.example.com/oauth/client.json",
    );
  });

  test("loopback dashboards use the pre-known dev client", () => {
    expect(clientIdFor("http://localhost:5173")).toBe("http://localhost");
    expect(clientIdFor("http://127.0.0.1:5173")).toBe("http://localhost");
  });

  test("redirect URIs name this dashboard's own callback", () => {
    expect(redirectUriFor("https://app.noite.now")).toBe("https://app.noite.now/oauth/callback");
    expect(redirectUriFor("http://localhost:5173")).toBe("http://localhost:5173/oauth/callback");
  });
});

describe("newOAuthState", () => {
  test("states are unique and URL-safe", () => {
    const states = new Set([newOAuthState(), newOAuthState(), newOAuthState()]);
    expect(states.size).toBe(3);
    for (const state of states) {
      expect(state).toMatch(/^[A-Za-z0-9_-]{22}$/);
    }
  });

  test("16 random bytes encode to 22 unpadded chars", () => {
    expect(newOAuthState()).toHaveLength(22);
  });
});

describe("parseMetadata", () => {
  const doc = {
    issuer: "https://api.example.com",
    authorization_endpoint: "https://api.example.com/oauth/authorize",
    token_endpoint: "https://api.example.com/oauth/token",
    revocation_endpoint: "https://api.example.com/oauth/revoke",
  };

  test("accepts the runner's own document", () => {
    expect(parseMetadata("https://api.example.com", doc)).toEqual({
      issuer: "https://api.example.com",
      authorization_endpoint: doc.authorization_endpoint,
      token_endpoint: doc.token_endpoint,
      revocation_endpoint: doc.revocation_endpoint,
    });
  });

  test("the discovery path is the RFC 8414 well-known", () => {
    expect(DISCOVERY_PATH).toBe("/.well-known/oauth-authorization-server");
  });

  test("a foreign issuer refuses: the remembered origin decides", () => {
    expect(() =>
      parseMetadata("https://api.example.com", { ...doc, issuer: "https://evil.example" }),
    ).toThrow(/not this runner/);
  });

  test("endpoints on another origin refuse", () => {
    expect(() =>
      parseMetadata("https://api.example.com", {
        ...doc,
        token_endpoint: "https://evil.example/oauth/token",
      }),
    ).toThrow(/another origin/);
  });

  test("missing endpoints and non-JSON refuse", () => {
    expect(() => parseMetadata("https://api.example.com", {})).toThrow(/missing|not this runner/);
    expect(() => parseMetadata("https://api.example.com", null)).toThrow(/JSON/);
    expect(() => parseMetadata("https://api.example.com", "text")).toThrow();
  });
});

describe("buildAuthorizeUrl", () => {
  test("interactive sign-in carries PKCE S256 and no prompt", () => {
    const url = new URL(
      buildAuthorizeUrl({
        authorizationEndpoint: "https://api.example.com/oauth/authorize",
        clientId: "https://app.noite.now/oauth/client.json",
        redirectUri: "https://app.noite.now/oauth/callback",
        scopes: ["project:read", "project:deploy"],
        resource: "noite:project:abc",
        state: "s",
        challenge: "c",
        prompt: null,
      }),
    );
    expect(url.searchParams.get("response_type")).toBe("code");
    expect(url.searchParams.get("scope")).toBe("project:read project:deploy");
    expect(url.searchParams.get("resource")).toBe("noite:project:abc");
    expect(url.searchParams.get("code_challenge_method")).toBe("S256");
    expect(url.searchParams.get("prompt")).toBeNull();
  });

  test("silent re-auth sends prompt=none", () => {
    const url = new URL(
      buildAuthorizeUrl({
        authorizationEndpoint: "https://api.example.com/oauth/authorize",
        clientId: "http://localhost",
        redirectUri: "http://localhost:5173/oauth/callback",
        scopes: ["project:read"],
        resource: "noite:instance",
        state: "s",
        challenge: "c",
        prompt: "none",
      }),
    );
    expect(url.searchParams.get("prompt")).toBe("none");
  });
});

describe("validateCallback", () => {
  const stored = { state: "state-123", runnerOrigin: "https://api.example.com" };

  test("a matching code + state validates", () => {
    const result = validateCallback(new URLSearchParams("code=code-1&state=state-123"), stored);
    expect(result).toEqual({ ok: true, code: "code-1" });
  });

  test("a state mismatch refuses without naming the stored value", () => {
    const result = validateCallback(new URLSearchParams("code=code-1&state=other"), stored);
    expect(result.ok).toBe(false);
    if (!result.ok) {
      expect(result.error).toBe("state_mismatch");
    }
  });

  test("a missing state refuses", () => {
    expect(validateCallback(new URLSearchParams("code=code-1"), stored).ok).toBe(false);
  });

  test("an iss mismatch refuses (RFC 9207), a matching iss passes", () => {
    const bad = validateCallback(
      new URLSearchParams("code=code-1&state=state-123&iss=https%3A%2F%2Fevil.example"),
      stored,
    );
    expect(bad.ok).toBe(false);
    if (!bad.ok) {
      expect(bad.error).toBe("iss_mismatch");
    }
    const good = validateCallback(
      new URLSearchParams("code=code-1&state=state-123&iss=https%3A%2F%2Fapi.example.com"),
      stored,
    );
    expect(good).toEqual({ ok: true, code: "code-1" });
  });

  test("runner error redirects map through, never retry", () => {
    for (const error of ["login_required", "consent_required", "access_denied"]) {
      const result = validateCallback(
        new URLSearchParams(`error=${error}&error_description=nope&state=state-123`),
        stored,
      );
      expect(result).toEqual({ ok: false, error, description: "nope" });
    }
  });

  test("a code-less success refuses", () => {
    expect(validateCallback(new URLSearchParams("state=state-123"), stored).ok).toBe(false);
  });
});

describe("round-trip storage", () => {
  test("save + take returns the entry and clears it", () => {
    const store = memoryStore();
    saveRoundtrip(store, ROUNDTRIP);
    expect(takeRoundtrip(store)).toEqual(ROUNDTRIP);
    expect(store.getItem(ROUNDTRIP_KEY)).toBeNull();
    expect(takeRoundtrip(store)).toBeNull();
  });

  test("garbage reads as no round-trip", () => {
    expect(takeRoundtrip(memoryStore({ [ROUNDTRIP_KEY]: "not json" }))).toBeNull();
    expect(takeRoundtrip(memoryStore({ [ROUNDTRIP_KEY]: "{}" }))).toBeNull();
    expect(takeRoundtrip(null)).toBeNull();
  });

  test("the store never holds token-shaped values", () => {
    const store = memoryStore();
    saveRoundtrip(store, ROUNDTRIP);
    expect(storageHoldsToken(store)).toBe(false);
    store.setItem("noite.runner-url", "https://api.example.com");
    expect(storageHoldsToken(store)).toBe(false);
  });

  test("storageHoldsToken spots leaked bearers", () => {
    const store = memoryStore({ leak: `{"token":"nt_${"a".repeat(20)}"}` });
    expect(storageHoldsToken(store)).toBe(true);
  });
});

describe("silent no-loop guards", () => {
  test("fresh storage allows silent; a failure cools down", () => {
    const store = memoryStore();
    expect(silentAllowed(store)).toBe(true);
    noteSilentFailed(store, 1_000);
    expect(silentAllowed(store, 2_000)).toBe(false);
    expect(silentAllowed(store, 1_000 + 10 * 60 * 1000)).toBe(true);
  });

  test("success clears the failure marker", () => {
    const store = memoryStore({ [SILENT_FAILED_AT_KEY]: "1000" });
    expect(silentAllowed(store, 2000)).toBe(false);
    clearSilentFailed(store);
    expect(silentAllowed(store, 2000)).toBe(true);
  });
});

describe("projectIdFromResource", () => {
  test("a project resource restores its id", () => {
    expect(projectIdFromResource("noite:project:demo")).toBe("demo");
  });

  test("instance, target, empty, and malformed resources restore nothing", () => {
    expect(projectIdFromResource("noite:instance")).toBe("");
    expect(projectIdFromResource("noite:target:p:t")).toBe("");
    expect(projectIdFromResource("")).toBe("");
    expect(projectIdFromResource("noite:project:")).toBe("");
    expect(projectIdFromResource("noite:project:a:b")).toBe("");
    expect(projectIdFromResource("https://api.example.com")).toBe("");
  });
});

describe("callback error copy", () => {
  test("invalid_scope names the Project-field fix and keeps the URL", () => {
    expect(callbackTitleFor("invalid_scope")).toBe("Project sign-in needed");
    const body = callbackDescriptionFor(
      "invalid_scope",
      "requested scope exceeds this principal's grants",
    );
    expect(body).toContain("Project field");
    expect(body).toContain("runner URL is kept");
    expect(body).not.toContain("requested scope exceeds");
  });

  test("invalid_target names the resource fix and keeps the URL", () => {
    expect(callbackTitleFor("invalid_target")).toBe("Unknown resource");
    const body = callbackDescriptionFor("invalid_target", "resource must be noite:instance, ...");
    expect(body).toContain("Project field");
    expect(body).toContain("runner URL is kept");
  });

  test("known errors keep their existing copy; unknown errors pass through", () => {
    expect(callbackTitleFor("login_required")).toBe("Runner session ended");
    expect(callbackTitleFor("consent_required")).toBe("Approval needed again");
    expect(callbackTitleFor("access_denied")).toBe("Request denied");
    expect(callbackTitleFor("server_error")).toBe("Sign-in failed");
    expect(callbackDescriptionFor("server_error", "try again")).toBe("try again");
  });
});
