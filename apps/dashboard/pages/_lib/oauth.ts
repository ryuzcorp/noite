// OAuth 2.1 sign-in against the user's runner (SPEC-V2 §4.3–4.4). Pure
// logic only: discovery validation, authorize-URL building, callback
// validation, and the silent-attempt guards. Browser navigation and token
// storage live in `auth-flow.ts`; the bearer itself lives in `session.ts`
// (memory only). Nothing here touches the DOM, fetch, or atoms, so every
// export below is unit-testable without a browser.

/** RFC 8414 metadata path on the runner origin. */
export const DISCOVERY_PATH = "/.well-known/oauth-authorization-server";

/** sessionStorage key for the authorize round-trip (state, verifier, runner
 * and endpoints — never the token). Cleared when the callback returns. */
export const ROUNDTRIP_KEY = "noite.oauth.roundtrip";

/** sessionStorage key for the last failed silent round-trip (unix ms). A
 * failed silent attempt cools down before the next one, so a dead consent
 * can never wedge the dashboard into a redirect loop across page loads. */
export const SILENT_FAILED_AT_KEY = "noite.oauth.silent-failed-at";

/** Cool-down after a failed silent round-trip before another may start. */
export const SILENT_FAIL_COOLDOWN_MS = 10 * 60 * 1000;

/** The dev client the runner pre-knows: any loopback redirect validates. */
export const DEV_CLIENT_ID = "http://localhost";

/** Pre-known first-party client id (bare origin). The dashboard sends its
 * own CIMD URL instead (see `clientIdFor`); the runner resolves it through
 * the CIMD fetch path with the same no-refresh posture. */
export const FIRST_PARTY_CLIENT_ID = "https://app.noite.now";

export interface AuthorizationMetadata {
  issuer: string;
  authorization_endpoint: string;
  token_endpoint: string;
  revocation_endpoint: string;
}

export interface Roundtrip {
  state: string;
  verifier: string;
  runnerOrigin: string;
  authorizationEndpoint: string;
  tokenEndpoint: string;
  /** Exact `redirect_uri` sent at authorize time (loopback ports flex, so
   * the callback recomputes only when the entry predates this field). */
  redirectUri: string;
  /** Exact `client_id` sent at authorize time. */
  clientId: string;
  /** Path (+query) to return to after the callback, Void-router navigated. */
  returnTo: string;
  scopes: string;
  /** `noite:instance` | `noite:project:<id>` wire value, replayed on silent. */
  resource: string;
  silent: boolean;
}

type StorageLike = Pick<Storage, "getItem" | "removeItem" | "setItem">;

/** 128 random bits as base64url (no padding): the OAuth `state`. */
export function newOAuthState(): string {
  return base64urlBytes(crypto.getRandomValues(new Uint8Array(16)));
}

/** 64 random bytes → 86 base64url chars, inside the RFC 7636 43..128 range. */
export function newVerifier(): string {
  return base64urlBytes(crypto.getRandomValues(new Uint8Array(64)));
}

/** S256 code challenge for a verifier (always 43 chars). */
export async function s256Challenge(verifier: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier));
  return base64urlBytes(new Uint8Array(digest));
}

function base64urlBytes(bytes: Uint8Array): string {
  let s = "";
  for (const byte of bytes) {
    s += String.fromCharCode(byte);
  }
  return btoa(s).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
}

/**
 * Which `client_id` this dashboard sends. The prod origin is the runner's
 * pre-known first-party client (bare id: no fetch, deterministic, SPEC
 * canonical). Any other https dashboard (custom origins) identifies by its
 * own Client ID Metadata Document, which the dashboard serves at
 * `/oauth/client.json` (see `middleware/02.oauth-client.ts`): the runner
 * fetches it, so custom origins self-host with no runner change. A
 * loopback dev dashboard is never fetchable (the runner's SSRF guard
 * refuses it), so it uses the runner's pre-known dev client, which accepts
 * any loopback redirect.
 */
export function clientIdFor(dashboardOrigin: string): string {
  const origin = trimSlash(dashboardOrigin.trim().toLowerCase());
  if (origin === FIRST_PARTY_CLIENT_ID) {
    return FIRST_PARTY_CLIENT_ID;
  }
  if (origin.startsWith("https://")) {
    return `${origin}/oauth/client.json`;
  }
  return DEV_CLIENT_ID;
}

/** The redirect target the client document registers: this dashboard's
 * own `/oauth/callback` (exact match server-side; loopback ports flex). */
export function redirectUriFor(dashboardOrigin: string): string {
  return `${trimSlash(dashboardOrigin.trim())}/oauth/callback`;
}

function trimSlash(origin: string): string {
  return origin.endsWith("/") ? origin.slice(0, -1) : origin;
}

/** Parse + validate the runner's discovery document. The issuer must be the
 * remembered runner origin itself and every endpoint must live on that same
 * origin: a swapped document (or a swapped runner mid-flow) refuses here,
 * before any code or token travels. Throws on the first problem. */
export function parseMetadata(runnerOrigin: string, body: unknown): AuthorizationMetadata {
  const origin = trimSlash(runnerOrigin);
  const doc = typeof body === "object" && body !== null ? (body as Record<string, unknown>) : null;
  if (doc === null) {
    throw new Error("Discovery did not answer JSON.");
  }
  const issuer = typeof doc["issuer"] === "string" ? doc["issuer"] : "";
  if (trimSlash(issuer) !== origin) {
    throw new Error(`Discovery issuer ${issuer || "(missing)"} is not this runner.`);
  }
  const pick = (name: string): string => {
    const value = doc[name];
    if (typeof value !== "string" || value === "") {
      throw new Error(`Discovery is missing ${name}.`);
    }
    let url: URL;
    try {
      url = new URL(value);
    } catch {
      throw new Error(`Discovery ${name} is not a URL.`);
    }
    if (url.origin !== origin) {
      throw new Error(`Discovery ${name} points at another origin.`);
    }
    return value;
  };
  return {
    issuer: origin,
    authorization_endpoint: pick("authorization_endpoint"),
    token_endpoint: pick("token_endpoint"),
    revocation_endpoint: pick("revocation_endpoint"),
  };
}

export interface AuthorizeInput {
  authorizationEndpoint: string;
  clientId: string;
  redirectUri: string;
  scopes: readonly string[];
  /** `noite:instance` | `noite:project:<id>` (runner refuses anything else). */
  resource: string;
  state: string;
  challenge: string;
  /** Silent re-auth runs `prompt=none`; the button runs no prompt. */
  prompt: "none" | null;
}

/** The exact authorize URL to navigate to (top-level: the session cookie is
 * `HttpOnly` + `SameSite=Lax`, so only a document navigation carries it). */
export function buildAuthorizeUrl(input: AuthorizeInput): string {
  const params = new URLSearchParams();
  params.set("response_type", "code");
  params.set("client_id", input.clientId);
  params.set("redirect_uri", input.redirectUri);
  params.set("scope", input.scopes.join(" "));
  params.set("resource", input.resource);
  params.set("state", input.state);
  params.set("code_challenge", input.challenge);
  params.set("code_challenge_method", "S256");
  if (input.prompt !== null) {
    params.set("prompt", input.prompt);
  }
  return `${input.authorizationEndpoint}?${params.toString()}`;
}

export type CallbackResult =
  | { readonly ok: true; readonly code: string }
  | { readonly ok: false; readonly error: string; readonly description: string };

/**
 * Validate the query the runner redirected back with. `state` must equal
 * the stored round-trip exactly (CSRF); `iss` (RFC 9207), when the runner
 * sends one, must equal the runner origin the flow started against. Error
 * redirects (`login_required`, `consent_required`, `access_denied`, …) map
 * to failures with the runner's description — the caller shows a Sign-in
 * button, never a retry loop.
 */
export function validateCallback(
  query: URLSearchParams,
  stored: Pick<Roundtrip, "state" | "runnerOrigin">,
): CallbackResult {
  const error = query.get("error");
  if (error !== null && error !== "") {
    return {
      ok: false,
      error,
      description: query.get("error_description") || error,
    };
  }
  const state = query.get("state") ?? "";
  if (state === "" || state !== stored.state) {
    return {
      ok: false,
      error: "state_mismatch",
      description: "The sign-in reply is not for this request. Start again.",
    };
  }
  const iss = query.get("iss");
  if (iss !== null && trimSlash(iss) !== trimSlash(stored.runnerOrigin)) {
    return {
      ok: false,
      error: "iss_mismatch",
      description: "The sign-in reply names another issuer. Start again.",
    };
  }
  const code = query.get("code") ?? "";
  if (code === "") {
    return {
      ok: false,
      error: "missing_code",
      description: "The runner returned no code. Start again.",
    };
  }
  return { ok: true, code };
}

/** Persist the authorize round-trip for the redirect (never the token). */
export function saveRoundtrip(store: StorageLike | null, roundtrip: Roundtrip): void {
  if (store === null) {
    return;
  }
  try {
    store.setItem(ROUNDTRIP_KEY, JSON.stringify(roundtrip));
  } catch {
    // Private mode: the callback cannot validate without this, so the
    // callback page reports it instead of throwing here.
  }
}

/** Load + clear the round-trip in one step: the entry never outlives the
 * redirect it belongs to. Returns `null` when nothing (or garbage) waits. */
export function takeRoundtrip(store: StorageLike | null): Roundtrip | null {
  if (store === null) {
    return null;
  }
  let raw: string | null = null;
  try {
    raw = store.getItem(ROUNDTRIP_KEY);
    store.removeItem(ROUNDTRIP_KEY);
  } catch {
    return null;
  }
  if (raw === null || raw === "") {
    return null;
  }
  try {
    const parsed = JSON.parse(raw) as Partial<Roundtrip>;
    if (
      typeof parsed.state !== "string" ||
      typeof parsed.verifier !== "string" ||
      typeof parsed.runnerOrigin !== "string" ||
      typeof parsed.tokenEndpoint !== "string" ||
      typeof parsed.authorizationEndpoint !== "string"
    ) {
      return null;
    }
    return {
      state: parsed.state,
      verifier: parsed.verifier,
      runnerOrigin: parsed.runnerOrigin,
      authorizationEndpoint: parsed.authorizationEndpoint,
      tokenEndpoint: parsed.tokenEndpoint,
      redirectUri: typeof parsed.redirectUri === "string" ? parsed.redirectUri : "",
      clientId: typeof parsed.clientId === "string" ? parsed.clientId : "",
      returnTo: typeof parsed.returnTo === "string" ? parsed.returnTo : "/",
      scopes: typeof parsed.scopes === "string" ? parsed.scopes : "",
      resource: typeof parsed.resource === "string" ? parsed.resource : "noite:instance",
      silent: parsed.silent === true,
    };
  } catch {
    return null;
  }
}

/** Record that a silent round-trip failed, so the next load cools down. */
export function noteSilentFailed(store: StorageLike | null, nowMs: number = Date.now()): void {
  if (store === null) {
    return;
  }
  try {
    store.setItem(SILENT_FAILED_AT_KEY, String(nowMs));
  } catch {
    // Best effort: without it the per-load flag still stops same-load loops.
  }
}

/** A silent attempt may start unless one failed within the cool-down: the
 * cross-load half of the no-loop guard (the per-load half is an in-memory
 * flag in `auth-flow.ts`, reset by every reload). */
export function silentAllowed(store: StorageLike | null, nowMs: number = Date.now()): boolean {
  if (store === null) {
    return true;
  }
  try {
    const raw = store.getItem(SILENT_FAILED_AT_KEY);
    if (raw === null || raw === "") {
      return true;
    }
    const at = Number(raw);
    if (!Number.isFinite(at)) {
      return true;
    }
    return nowMs - at >= SILENT_FAIL_COOLDOWN_MS;
  } catch {
    return true;
  }
}

/** A successful sign-in clears the failure marker: the next expiry may go
 * silent again immediately. */
export function clearSilentFailed(store: StorageLike | null): void {
  if (store === null) {
    return;
  }
  try {
    store.removeItem(SILENT_FAILED_AT_KEY);
  } catch {
    // Best effort.
  }
}

/** Scan every storage entry for token-shaped values. Tests assert the
 * round-trip store never holds one: the bearer stays in module memory. */
export function storageHoldsToken(store: StorageLike | null): boolean {
  if (store === null) {
    return false;
  }
  const seen: string[] = [];
  try {
    const length = (store as Storage).length;
    if (typeof length === "number") {
      for (let i = 0; i < length; i++) {
        const key = (store as Storage).key(i);
        if (key !== null) {
          seen.push(store.getItem(key) ?? "");
        }
      }
    }
  } catch {
    return false;
  }
  return seen.some((value) => /(^|["'\s])(nt_|ap_)[A-Za-z0-9_-]{8,}/.test(value));
}

/** The project id carried by an authorize `resource`, or `""` for the
 * instance resource and anything malformed. The sign-in form restores the
 * Project field from the remembered resource through this, so a
 * project-scoped teammate returns to a project-scoped sign-in instead of
 * failing against the instance. A project id is an identifier the operator
 * types, not a credential. */
export function projectIdFromResource(resource: string): string {
  const prefix = "noite:project:";
  if (!resource.startsWith(prefix)) {
    return "";
  }
  const id = resource.slice(prefix.length);
  if (id === "" || id.includes(":")) {
    return "";
  }
  return id;
}

/** Callback error title. `invalid_scope` means the principal holds no grant
 * covering the requested resource — for a project-scoped teammate that is
 * the Project field, not the scopes. */
export function callbackTitleFor(error: string): string {
  if (error === "login_required") {
    return "Runner session ended";
  }
  if (error === "consent_required") {
    return "Approval needed again";
  }
  if (error === "access_denied") {
    return "Request denied";
  }
  if (error === "invalid_scope") {
    return "Project sign-in needed";
  }
  if (error === "invalid_target") {
    return "Unknown resource";
  }
  return "Sign-in failed";
}

/** Callback error body. The scope/target cases name the fix (the Project
 * field; the runner URL stays remembered) instead of echoing the wire. */
export function callbackDescriptionFor(error: string, description: string): string {
  if (error === "login_required") {
    return "Your runner session ended, so automatic sign-in cannot proceed. Sign in to continue.";
  }
  if (error === "consent_required") {
    return "The runner needs your approval again before it issues a token. Sign in to continue.";
  }
  if (error === "access_denied") {
    return "The sign-in request was denied on the runner. Sign in to try again.";
  }
  if (error === "invalid_scope") {
    return "This runner account holds no grant for the requested resource — a project-scoped teammate signs in against their project, not the whole instance. Enter the project id in the Project field and sign in again; the runner URL is kept.";
  }
  if (error === "invalid_target") {
    return "The runner did not recognize that resource. Check the project id in the Project field (or empty it for an instance sign-in) and try again; the runner URL is kept.";
  }
  return description;
}
