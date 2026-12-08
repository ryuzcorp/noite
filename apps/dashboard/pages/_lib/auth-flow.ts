// Browser side effects for the OAuth flow: top-level navigations,
// discovery/token/revoke fetches, and the 401 handler the runner client
// calls. Pure decisions (URL building, validation, loop guards) live in
// `oauth.ts`; this module is glue over `location`, storage, and `fetch`
// by necessity. `FlowEnv` carries every global so tests inject fakes.

import {
  buildAuthorizeUrl,
  clientIdFor,
  clearSilentFailed,
  DISCOVERY_PATH,
  newOAuthState,
  newVerifier,
  noteSilentFailed,
  parseMetadata,
  redirectUriFor,
  saveRoundtrip,
  silentAllowed,
  s256Challenge,
  takeRoundtrip,
  validateCallback,
  type AuthorizationMetadata,
} from "./oauth.ts";
import { clearSession, getGrant, getSession, setSession } from "./session.ts";
import { bumpSession } from "./store.ts";
import {
  forgetSignedIn,
  loadRememberedRunner,
  loadWasSignedIn,
  rememberPairing,
  rememberSignedIn,
} from "./remembered.ts";
import { notePaired, noteRefused } from "./reachability.ts";

export interface FlowEnv {
  sessionStore: Storage | null;
  profileStore: Storage | null;
  origin: string;
  /** Current route, pathname + search: the post-sign-in return target. */
  path: string;
  navigate(url: string): void;
  getJson(url: string): Promise<unknown>;
  postForm(url: string, params: Record<string, string>): Promise<unknown>;
  /** Per-load silent flag: the in-memory half of the no-loop guard. */
  silentAttemptedThisLoad: boolean;
}

/** The live browser env, or `null` outside one (SSR, tests without fakes). */
export function browserEnv(): FlowEnv | null {
  if (typeof window === "undefined" || typeof location === "undefined") {
    return null;
  }
  return {
    sessionStore: sessionStorageLike(),
    profileStore: localStorageLike(),
    origin: location.origin,
    path: `${location.pathname}${location.search}`,
    navigate: (url: string) => location.assign(url),
    getJson: defaultGetJson,
    postForm: defaultPostForm,
    silentAttemptedThisLoad: false,
  };
}

function sessionStorageLike(): Storage | null {
  try {
    return globalThis.sessionStorage ?? null;
  } catch {
    return null;
  }
}

function localStorageLike(): Storage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

async function defaultGetJson(url: string): Promise<unknown> {
  let res: Response;
  try {
    res = await fetch(url, {
      redirect: "error",
      credentials: "omit",
      cache: "no-store",
      signal: AbortSignal.timeout(15_000),
    });
  } catch (error) {
    throw new Error(
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}`
        : "Cannot reach the runner.",
    );
  }
  if (!res.ok) {
    throw new Error(`Discovery answered ${res.status}.`);
  }
  return (await res.json()) as unknown;
}

async function defaultPostForm(url: string, params: Record<string, string>): Promise<unknown> {
  let res: Response;
  try {
    res = await fetch(url, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams(params).toString(),
      redirect: "error",
      credentials: "omit",
      cache: "no-store",
      signal: AbortSignal.timeout(15_000),
    });
  } catch (error) {
    throw new Error(
      error instanceof Error
        ? `Cannot reach the runner: ${error.message}`
        : "Cannot reach the runner.",
    );
  }
  const body = (await res.json().catch(() => null)) as {
    error?: unknown;
    error_description?: unknown;
  } | null;
  if (!res.ok) {
    const code = typeof body?.error === "string" ? body.error : `http_${res.status}`;
    const message = typeof body?.error_description === "string" ? body.error_description : code;
    throw new Error(message);
  }
  return body;
}

/** Discover + validate the runner's metadata (throws on transport or a
 * document that is not this runner's). */
export async function discoverRunner(
  env: FlowEnv,
  runnerOrigin: string,
): Promise<AuthorizationMetadata> {
  const doc = await env.getJson(`${runnerOrigin}${DISCOVERY_PATH}`);
  return parseMetadata(runnerOrigin, doc);
}

export interface SignInInput {
  runnerUrl: string;
  scopes: readonly string[];
  resource: string;
}

/** Interactive sign-in: stash the PKCE round-trip in sessionStorage, then a
 * top-level navigation to the runner's authorize page (the only way to
 * carry the `HttpOnly` session cookie). Throws when discovery fails — the
 * caller shows the message next to the Sign-in button. */
export async function startInteractiveSignIn(env: FlowEnv, input: SignInInput): Promise<void> {
  const meta = await discoverRunner(env, input.runnerUrl);
  const state = newOAuthState();
  const verifier = newVerifier();
  const challenge = await s256Challenge(verifier);
  const clientId = clientIdFor(env.origin);
  const redirectUri = redirectUriFor(env.origin);
  saveRoundtrip(env.sessionStore, {
    state,
    verifier,
    runnerOrigin: input.runnerUrl,
    authorizationEndpoint: meta.authorization_endpoint,
    tokenEndpoint: meta.token_endpoint,
    redirectUri,
    clientId,
    returnTo: env.path,
    scopes: input.scopes.join(" "),
    resource: input.resource,
    silent: false,
  });
  env.navigate(
    buildAuthorizeUrl({
      authorizationEndpoint: meta.authorization_endpoint,
      clientId,
      redirectUri,
      scopes: input.scopes,
      resource: input.resource,
      state,
      challenge,
      prompt: null,
    }),
  );
}

export type SilentStart = "started" | "skipped" | "offline";

/**
 * Silent re-auth (`prompt=none`) for an expiring/dead OAuth token. Starts at
 * most once per page load (the flag lives on the env) and never within the
 * cool-down after a failed silent round-trip. `offline` (the runner didn't
 * answer discovery) keeps the session: the banner shows retrying. Anything
 * else ineligible ends below in `handleUnauthorized`.
 */
export async function startSilentReauth(env: FlowEnv, input: SignInInput): Promise<SilentStart> {
  if (env.silentAttemptedThisLoad) {
    return "skipped";
  }
  if (!loadWasSignedIn(env.profileStore)) {
    return "skipped";
  }
  if (loadRememberedRunner(env.profileStore) !== input.runnerUrl) {
    return "skipped";
  }
  if (!silentAllowed(env.sessionStore)) {
    return "skipped";
  }
  let meta: AuthorizationMetadata;
  try {
    meta = await discoverRunner(env, input.runnerUrl);
  } catch {
    return "offline";
  }
  const state = newOAuthState();
  const verifier = newVerifier();
  const challenge = await s256Challenge(verifier);
  const clientId = clientIdFor(env.origin);
  const redirectUri = redirectUriFor(env.origin);
  env.silentAttemptedThisLoad = true;
  saveRoundtrip(env.sessionStore, {
    state,
    verifier,
    runnerOrigin: input.runnerUrl,
    authorizationEndpoint: meta.authorization_endpoint,
    tokenEndpoint: meta.token_endpoint,
    redirectUri,
    clientId,
    returnTo: env.path,
    scopes: input.scopes.join(" "),
    resource: input.resource,
    silent: true,
  });
  env.navigate(
    buildAuthorizeUrl({
      authorizationEndpoint: meta.authorization_endpoint,
      clientId,
      redirectUri,
      scopes: input.scopes,
      resource: input.resource,
      state,
      challenge,
      prompt: "none",
    }),
  );
  return "started";
}

export type UnauthorizedOutcome = "redirecting" | "ended" | "offline";

/**
 * The bearer may be dead (401, or expired before a call). OAuth sessions
 * re-auth silently with the stored scopes + resource, preserving the
 * current route; pairing grants and ineligible silents end the session so
 * the banner offers sign-in. `offline` (discovery unanswered) keeps the
 * session: the caller decides whether the runner proved itself up.
 * Called from the runner client only.
 */
export async function handleUnauthorized(env: FlowEnv): Promise<UnauthorizedOutcome> {
  const session = getSession();
  if (session === null || session.kind !== "oauth") {
    clearSession();
    bumpSession();
    noteRefused();
    return "ended";
  }
  const outcome = await startSilentReauth(env, {
    runnerUrl: session.runnerUrl,
    scopes: session.scopes,
    resource: session.resource ?? "noite:instance",
  });
  if (outcome === "started") {
    return "redirecting";
  }
  if (outcome === "offline") {
    return "offline";
  }
  clearSession();
  bumpSession();
  noteRefused();
  return "ended";
}

export type FinishResult =
  | { readonly ok: true; readonly returnTo: string }
  | { readonly ok: false; readonly error: string; readonly description: string };

/**
 * Finish the authorize round-trip on `/oauth/callback`: bind the stored
 * entry to the remembered runner (re-discovered metadata must name the
 * same token endpoint), validate the reply, exchange the code, and install
 * the bearer in memory. The round-trip entry is consumed either way.
 */
export async function finishCallback(env: FlowEnv, query: URLSearchParams): Promise<FinishResult> {
  const stored = takeRoundtrip(env.sessionStore);
  if (stored === null) {
    return {
      ok: false,
      error: "no_roundtrip",
      description:
        "This sign-in reply matches no request — storage may be blocked. Start again from Sign in.",
    };
  }
  const fail = (error: string, description: string): FinishResult => {
    if (stored.silent) {
      noteSilentFailed(env.sessionStore);
    }
    return { ok: false, error, description };
  };
  const remembered = loadRememberedRunner(env.profileStore);
  if (remembered === null || remembered !== stored.runnerOrigin) {
    return fail(
      "runner_changed",
      "The remembered runner changed mid-sign-in. Start again from Sign in.",
    );
  }
  let meta: AuthorizationMetadata;
  try {
    meta = await discoverRunner(env, stored.runnerOrigin);
  } catch (error) {
    return fail(
      "discovery_failed",
      error instanceof Error ? error.message : "Cannot reach the runner.",
    );
  }
  if (meta.token_endpoint !== stored.tokenEndpoint) {
    return fail(
      "endpoint_changed",
      "The runner's token endpoint changed mid-sign-in. Start again from Sign in.",
    );
  }
  const checked = validateCallback(query, stored);
  if (!checked.ok) {
    return fail(checked.error, checked.description);
  }
  let token: { access_token?: unknown; scope?: unknown; expires_in?: unknown };
  try {
    token = (await env.postForm(stored.tokenEndpoint, {
      grant_type: "authorization_code",
      code: checked.code,
      redirect_uri: stored.redirectUri !== "" ? stored.redirectUri : redirectUriFor(env.origin),
      client_id: stored.clientId !== "" ? stored.clientId : clientIdFor(env.origin),
      code_verifier: stored.verifier,
    })) as typeof token;
  } catch (error) {
    return fail(
      "exchange_failed",
      error instanceof Error ? error.message : "Code exchange failed.",
    );
  }
  if (typeof token.access_token !== "string" || token.access_token === "") {
    return fail("exchange_failed", "The runner returned no access token.");
  }
  const scope = typeof token.scope === "string" && token.scope !== "" ? token.scope : stored.scopes;
  const scopes = scope.split(" ").filter((item) => item !== "");
  const expiresAt =
    typeof token.expires_in === "number" && Number.isFinite(token.expires_in)
      ? new Date(Date.now() + token.expires_in * 1000).toISOString()
      : null;
  setSession(
    {
      kind: "oauth",
      runnerUrl: stored.runnerOrigin,
      grantId: "",
      principalId: "",
      scope,
      scopes,
      expiresAt,
      resource: stored.resource,
    },
    token.access_token,
  );
  rememberSignedIn(env.profileStore);
  clearSilentFailed(env.sessionStore);
  rememberPairing(stored.runnerOrigin, scopes, stored.resource);
  notePaired();
  const returnTo =
    stored.returnTo.startsWith("/") && !stored.returnTo.startsWith("//") ? stored.returnTo : "/";
  return { ok: true, returnTo };
}

/** Sign out: revoke the bearer at the discovered endpoint (best effort),
 * then drop the session either way. Explicit sign-out also clears the
 * returning-profile flag, so the next load shows Sign-in, not a silent. */
export async function signOut(env: FlowEnv): Promise<void> {
  const session = getSession();
  const grant = getGrant();
  if (session?.kind === "oauth" && grant !== null) {
    try {
      const meta = await discoverRunner(env, session.runnerUrl);
      await env.postForm(meta.revocation_endpoint, {
        token: grant,
        token_type_hint: "access_token",
      });
    } catch {
      // Revocation is best-effort on the way out; the session drops either way.
    }
  }
  clearSession();
  forgetSignedIn(env.profileStore);
  bumpSession();
}
