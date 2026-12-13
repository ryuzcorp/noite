// Tests for the OAuth side-effect flow with a fake env (no DOM, no
// network): silent guards, callback finish, the 401 path, and sign-out.
// Pure validation lives in `oauth.test.ts`; here the env stands in for
// `location`, storage, and `fetch`.

import { afterEach, describe, expect, test } from "vite-plus/test";

import {
  finishCallback,
  handleUnauthorized,
  signOut,
  startInteractiveSignIn,
  startSilentReauth,
  type FlowEnv,
} from "./auth-flow.ts";
import { ROUNDTRIP_KEY, SILENT_FAILED_AT_KEY } from "./oauth.ts";
import { REMEMBERED_RUNNER_KEY, WAS_SIGNED_IN_KEY } from "./remembered.ts";
import { clearSession, getSession, setSession } from "./session.ts";

const RUNNER = "https://api.example.com";
const META = {
  issuer: RUNNER,
  authorization_endpoint: `${RUNNER}/oauth/authorize`,
  token_endpoint: `${RUNNER}/oauth/token`,
  revocation_endpoint: `${RUNNER}/oauth/revoke`,
};

interface FakeNet {
  navigated: string[];
  revoked: Array<Record<string, string>>;
  failDiscovery: boolean;
}

function fakeEnv(net: FakeNet): { env: FlowEnv; session: Storage; profile: Storage } {
  const sessionData = new Map<string, string>();
  const profileData = new Map<string, string>();
  const backing = (data: Map<string, string>): Storage =>
    ({
      length: data.size,
      key: (i: number) => [...data.keys()][i] ?? null,
      getItem: (k: string) => data.get(k) ?? null,
      setItem: (k: string, v: string) => void data.set(k, v),
      removeItem: (k: string) => void data.delete(k),
      clear: () => data.clear(),
    }) as Storage;
  const session = backing(sessionData);
  const profile = backing(profileData);
  const env: FlowEnv = {
    sessionStore: session,
    profileStore: profile,
    origin: "https://app.noite.now",
    path: "/projects",
    navigate: (url: string) => void net.navigated.push(url),
    getJson: async () => {
      if (net.failDiscovery) {
        throw new Error("Cannot reach the runner: down.");
      }
      return structuredClone(META);
    },
    postForm: async (url: string, params: Record<string, string>) => {
      if (url === `${RUNNER}/oauth/revoke`) {
        net.revoked.push(params);
        return {};
      }
      expect(url).toBe(`${RUNNER}/oauth/token`);
      expect(params["grant_type"]).toBe("authorization_code");
      expect(params["code"]).toBe("code-1");
      expect(params["code_verifier"]).not.toBe("");
      return { access_token: "nt_secret", scope: "project:read", expires_in: 900 };
    },
    silentAttemptedThisLoad: false,
  };
  return { env, session, profile };
}

function oauthSession() {
  setSession(
    {
      kind: "oauth",
      runnerUrl: RUNNER,
      grantId: "",
      principalId: "",
      scope: "project:read",
      scopes: ["project:read"],
      expiresAt: new Date(Date.now() + 60_000).toISOString(),
      resource: "noite:instance",
    },
    "nt_old",
  );
}

afterEach(() => {
  clearSession();
});

describe("startInteractiveSignIn", () => {
  test("stashes the round-trip and navigates to authorize without prompt", async () => {
    const net: FakeNet = { navigated: [], revoked: [], failDiscovery: false };
    const { env, session } = fakeEnv(net);
    await startInteractiveSignIn(env, {
      runnerUrl: RUNNER,
      scopes: ["project:read"],
      resource: "noite:instance",
    });
    expect(net.navigated).toHaveLength(1);
    const url = new URL(net.navigated[0]);
    expect(url.origin + url.pathname).toBe(`${RUNNER}/oauth/authorize`);
    expect(url.searchParams.get("prompt")).toBeNull();
    expect(url.searchParams.get("response_type")).toBe("code");
    const stored = JSON.parse(session.getItem(ROUNDTRIP_KEY) ?? "{}") as Record<string, unknown>;
    expect(stored["runnerOrigin"]).toBe(RUNNER);
    expect(stored["silent"]).toBe(false);
    expect(stored["returnTo"]).toBe("/projects");
    // The verifier travels only in storage; the challenge only in the URL.
    expect(typeof stored["verifier"]).toBe("string");
    expect(url.searchParams.get("code_challenge")).not.toBe(stored["verifier"]);
  });

  test("discovery failure throws before navigating", async () => {
    const net: FakeNet = { navigated: [], revoked: [], failDiscovery: true };
    const { env } = fakeEnv(net);
    await expect(
      startInteractiveSignIn(env, {
        runnerUrl: RUNNER,
        scopes: ["project:read"],
        resource: "noite:instance",
      }),
    ).rejects.toThrow();
    expect(net.navigated).toHaveLength(0);
  });
});

describe("startSilentReauth", () => {
  function eligible(): { net: FakeNet; env: FlowEnv } {
    const net: FakeNet = { navigated: [], revoked: [], failDiscovery: false };
    const { env, profile } = fakeEnv(net);
    profile.setItem(WAS_SIGNED_IN_KEY, "1");
    profile.setItem(REMEMBERED_RUNNER_KEY, RUNNER);
    return { net, env };
  }

  test("a returning profile goes silent once per load", async () => {
    const { net, env } = eligible();
    expect(
      await startSilentReauth(env, {
        runnerUrl: RUNNER,
        scopes: ["project:read"],
        resource: "noite:instance",
      }),
    ).toBe("started");
    expect(net.navigated[0]).toContain("prompt=none");
    expect(
      await startSilentReauth(env, {
        runnerUrl: RUNNER,
        scopes: ["project:read"],
        resource: "noite:instance",
      }),
    ).toBe("skipped");
    expect(net.navigated).toHaveLength(1);
  });

  test("fresh profiles, changed runners, and cool-downs skip", async () => {
    const fresh = eligible();
    fresh.env.profileStore?.removeItem(WAS_SIGNED_IN_KEY);
    expect(
      await startSilentReauth(fresh.env, {
        runnerUrl: RUNNER,
        scopes: ["project:read"],
        resource: "noite:instance",
      }),
    ).toBe("skipped");

    const moved = eligible();
    moved.env.profileStore?.setItem(REMEMBERED_RUNNER_KEY, "https://other.example");
    expect(
      await startSilentReauth(moved.env, {
        runnerUrl: RUNNER,
        scopes: ["project:read"],
        resource: "noite:instance",
      }),
    ).toBe("skipped");

    const cooled = eligible();
    cooled.env.sessionStore?.setItem(SILENT_FAILED_AT_KEY, String(Date.now()));
    expect(
      await startSilentReauth(cooled.env, {
        runnerUrl: RUNNER,
        scopes: ["project:read"],
        resource: "noite:instance",
      }),
    ).toBe("skipped");
  });

  test("an unreachable runner reports offline and keeps the session", async () => {
    const { env } = eligible();
    const down: FakeNet = { navigated: [], revoked: [], failDiscovery: true };
    const { env: downEnv } = (() => {
      const built = fakeEnv(down);
      built.profile.setItem(WAS_SIGNED_IN_KEY, "1");
      built.profile.setItem(REMEMBERED_RUNNER_KEY, RUNNER);
      return built;
    })();
    void env;
    expect(
      await startSilentReauth(downEnv, {
        runnerUrl: RUNNER,
        scopes: ["project:read"],
        resource: "noite:instance",
      }),
    ).toBe("offline");
    expect(down.navigated).toHaveLength(0);
  });
});

describe("finishCallback", () => {
  function withRoundtrip(silent: boolean): { net: FakeNet; env: FlowEnv } {
    const net: FakeNet = { navigated: [], revoked: [], failDiscovery: false };
    const { env, session, profile } = fakeEnv(net);
    profile.setItem(REMEMBERED_RUNNER_KEY, RUNNER);
    session.setItem(
      ROUNDTRIP_KEY,
      JSON.stringify({
        state: "s1",
        verifier: "v1",
        runnerOrigin: RUNNER,
        authorizationEndpoint: `${RUNNER}/oauth/authorize`,
        tokenEndpoint: `${RUNNER}/oauth/token`,
        redirectUri: "https://app.noite.now/oauth/callback",
        clientId: "https://app.noite.now/oauth/client.json",
        returnTo: "/projects",
        scopes: "project:read",
        resource: "noite:instance",
        silent,
      }),
    );
    return { net, env };
  }

  test("a valid code installs the bearer in memory and returns the route", async () => {
    const { net, env } = withRoundtrip(false);
    void net;
    const result = await finishCallback(env, new URLSearchParams("code=code-1&state=s1"));
    expect(result).toEqual({ ok: true, returnTo: "/projects" });
    expect(getSession()?.runnerUrl).toBe(RUNNER);
    expect(getSession()?.kind).toBe("oauth");
    expect(env.profileStore?.getItem(WAS_SIGNED_IN_KEY)).toBe("1");
    // The round-trip is consumed; the bearer is nowhere in storage.
    expect(env.sessionStore?.getItem(ROUNDTRIP_KEY)).toBeNull();
    expect(env.sessionStore?.getItem("token")).toBeNull();
  });

  test("a state mismatch fails and consumes the entry", async () => {
    const { env } = withRoundtrip(false);
    const result = await finishCallback(env, new URLSearchParams("code=code-1&state=wrong"));
    expect(result.ok).toBe(false);
    if (!result.ok) {
      expect(result.error).toBe("state_mismatch");
    }
    expect(getSession()).toBeNull();
    expect(env.sessionStore?.getItem(ROUNDTRIP_KEY)).toBeNull();
  });

  test("login_required from a silent round-trip cools the next one down", async () => {
    const { env } = withRoundtrip(true);
    const result = await finishCallback(env, new URLSearchParams("error=login_required&state=s1"));
    expect(result).toEqual({ ok: false, error: "login_required", description: "login_required" });
    expect(env.sessionStore?.getItem(SILENT_FAILED_AT_KEY)).not.toBeNull();
  });

  test("a changed runner or endpoint mid-flow refuses", async () => {
    const moved = withRoundtrip(false);
    moved.env.profileStore?.setItem(REMEMBERED_RUNNER_KEY, "https://other.example");
    const movedResult = await finishCallback(
      moved.env,
      new URLSearchParams("code=code-1&state=s1"),
    );
    expect(movedResult.ok).toBe(false);

    const { env } = withRoundtrip(false);
    env.getJson = async () => ({ ...META, token_endpoint: "https://api.example.com/oauth/token2" });
    const result = await finishCallback(env, new URLSearchParams("code=code-1&state=s1"));
    expect(result).toEqual({
      ok: false,
      error: "endpoint_changed",
      description: "The runner's token endpoint changed mid-sign-in. Start again from Sign in.",
    });
  });
});

describe("handleUnauthorized", () => {
  test("an OAuth 401 re-auths silently, preserving the route", async () => {
    const net: FakeNet = { navigated: [], revoked: [], failDiscovery: false };
    const { env, profile } = fakeEnv(net);
    profile.setItem(WAS_SIGNED_IN_KEY, "1");
    profile.setItem(REMEMBERED_RUNNER_KEY, RUNNER);
    oauthSession();
    expect(await handleUnauthorized(env)).toBe("redirecting");
    expect(net.navigated[0]).toContain("prompt=none");
    expect(new URL(net.navigated[0]).searchParams.get("resource")).toBe("noite:instance");
  });

  test("without a returning profile the session ends for sign-in", async () => {
    const net: FakeNet = { navigated: [], revoked: [], failDiscovery: false };
    const { env, profile } = fakeEnv(net);
    profile.setItem(REMEMBERED_RUNNER_KEY, RUNNER);
    oauthSession();
    expect(await handleUnauthorized(env)).toBe("ended");
    expect(getSession()).toBeNull();
    expect(net.navigated).toHaveLength(0);
  });

  test("a pairing 401 keeps the old end-session behavior", async () => {
    const net: FakeNet = { navigated: [], revoked: [], failDiscovery: false };
    const { env } = fakeEnv(net);
    setSession(
      {
        kind: "pairing",
        runnerUrl: RUNNER,
        grantId: "g1",
        principalId: "p1",
        scope: "project:read",
        scopes: ["project:read"],
        expiresAt: null,
        resource: null,
      },
      "ap_code",
    );
    expect(await handleUnauthorized(env)).toBe("ended");
    expect(getSession()).toBeNull();
    expect(net.navigated).toHaveLength(0);
  });
});

describe("signOut", () => {
  test("revokes the bearer, drops the session, and clears the profile flag", async () => {
    const net: FakeNet = { navigated: [], revoked: [], failDiscovery: false };
    const { env, profile } = fakeEnv(net);
    profile.setItem(WAS_SIGNED_IN_KEY, "1");
    oauthSession();
    await signOut(env);
    expect(net.revoked).toEqual([{ token: "nt_old", token_type_hint: "access_token" }]);
    expect(getSession()).toBeNull();
    expect(profile.getItem(WAS_SIGNED_IN_KEY)).toBeNull();
  });
});
