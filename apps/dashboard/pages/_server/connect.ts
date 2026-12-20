// Instance sign-in and connection flows (OAuth 2.1 authorization code + PKCE,
// server-side): URL validation + SSRF fencing, runner discovery, pending state
// storage, authorize URL construction, callback validation, token exchange,
// `/api/v1/me` identity check, and encrypted token persistence.

import { SCOPES } from "../_identity/scopes.ts";
import { ConsoleError } from "./errors.ts";
import { fetchNoRedirect, readJsonLimited, type FetchLike } from "./http.ts";
import {
  assertPublicInstanceTarget,
  isLoopbackOrigin,
  normalizeInstanceOrigin,
  resolveHostPublicDns,
  type HostResolver,
} from "./origins.ts";
import { createConsoleSession, markSessionFresh, type CreatedConsoleSession } from "./session.ts";
import {
  deleteConsoleSessionById,
  deleteConsoleUser,
  deleteInstanceRow,
  deletePending,
  getInstance,
  getInstanceByOriginPrincipal,
  getOwnedInstance,
  getPending,
  insertConnectedInstance,
  insertPending,
  insertUserAndInstance,
  listInstances,
  mostRecentlyUsedInstance,
  purgeExpiredPending,
  setInstanceSigninEnabled,
  updateReconnectedInstance,
  type InstanceRow,
  type PendingMode,
  type PendingRow,
} from "./store.ts";
import { decryptToken, encryptToken, randomBase64Url, s256CodeChallenge } from "./vault.ts";

export type { FetchLike } from "./http.ts";

export const DISCOVERY_PATH = "/.well-known/oauth-authorization-server";
export const RESOURCE = "noite:instance";
export const CONSOLE_CLIENT_ID = "https://app.noite.now";
export const DEV_CLIENT_ID = "http://localhost";
export const PENDING_TTL_MS = 10 * 60 * 1000;
export const OAUTH_NONCE_COOKIE = "__Host-noite_oauth_nonce";
export const DEV_OAUTH_NONCE_COOKIE = "noite_oauth_nonce";
export const PENDING_TTL_SECONDS = Math.floor(PENDING_TTL_MS / 1000);
const SIGNIN_NOT_ENABLED_MESSAGE =
  "This instance is connected to a console account but is not allowed to sign in. Sign in with your sign-in instance and enable it on the Account page.";

export interface DiscoveryMetadata {
  issuer: string;
  authorizationEndpoint: string;
  tokenEndpoint: string;
  revocationEndpoint: string;
}

function trimSlash(value: string): string {
  return value.endsWith("/") ? value.slice(0, -1) : value;
}

function timingSafeEqualText(left: string, right: string): boolean {
  const a = new TextEncoder().encode(left);
  const b = new TextEncoder().encode(right);
  let diff = a.length ^ b.length;
  const length = Math.max(a.length, b.length);
  for (let index = 0; index < length; index++) {
    diff |= (a[index] ?? 0) ^ (b[index] ?? 0);
  }
  return diff === 0;
}

/** Production nonce cookies use the __Host prefix; loopback dev keeps the
 * plain name so the http dev origin can set it without Domain/Secure. */
export function oauthNonceCookieName(consoleOrigin: string): string {
  return isLoopbackOrigin(consoleOrigin) ? DEV_OAUTH_NONCE_COOKIE : OAUTH_NONCE_COOKIE;
}

/** Short-lived HttpOnly, SameSite=Lax cookie binding the OAuth round-trip
 * to the browser that started it. Host-only; Secure on https origins. */
export function serializeOAuthNonceCookie(consoleOrigin: string, nonce: string): string {
  const loopback = isLoopbackOrigin(consoleOrigin);
  const name = oauthNonceCookieName(consoleOrigin);
  const secure = consoleOrigin.startsWith("https://") ? "; Secure" : "";
  const path = loopback ? "/oauth/callback" : "/";
  return `${name}=${nonce}; Path=${path}; HttpOnly${secure}; SameSite=Lax; Max-Age=${PENDING_TTL_SECONDS}`;
}

export function clearOAuthNonceCookie(consoleOrigin: string): string {
  const loopback = isLoopbackOrigin(consoleOrigin);
  const name = oauthNonceCookieName(consoleOrigin);
  const secure = consoleOrigin.startsWith("https://") ? "; Secure" : "";
  const path = loopback ? "/oauth/callback" : "/";
  return `${name}=; Path=${path}; HttpOnly${secure}; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT`;
}

export function readCookie(header: string | null, name: string): string | null {
  if (header === null || header === "") {
    return null;
  }
  for (const part of header.split(";")) {
    const separator = part.indexOf("=");
    if (separator === -1) {
      continue;
    }
    if (part.slice(0, separator).trim() === name) {
      return part.slice(separator + 1).trim();
    }
  }
  return null;
}

export function clientIdFor(consoleOrigin: string): string {
  return isLoopbackOrigin(consoleOrigin) ? DEV_CLIENT_ID : CONSOLE_CLIENT_ID;
}

export function redirectUriFor(consoleOrigin: string): string {
  return `${trimSlash(consoleOrigin)}/oauth/callback`;
}

export function requestedScope(): string {
  return [...SCOPES.map((option) => option.scope), "offline_access"].join(" ");
}

/** Same-origin console path from external input, else `fallback`. */
export function sanitizeReturnTo(raw: string | null | undefined, fallback: string): string {
  if (typeof raw !== "string" || raw === "" || !raw.startsWith("/")) {
    return fallback;
  }
  if (raw.startsWith("//") || raw.startsWith("/\\")) {
    return fallback;
  }
  try {
    const parsed = new URL(raw, "https://console.invalid");
    if (parsed.origin !== "https://console.invalid") {
      return fallback;
    }
    const normalized = `${parsed.pathname}${parsed.search}${parsed.hash}`;
    if (normalized.startsWith("//") || normalized.startsWith("/\\")) {
      return fallback;
    }
    return normalized;
  } catch {
    return fallback;
  }
}

/** Accept a bare host (`noite.now`) as `https://noite.now`. */
export function normalizeInstanceInput(raw: string, options: { allowLoopback: boolean }): string {
  const trimmed = raw.trim();
  const withScheme = trimmed.includes("://") ? trimmed : `https://${trimmed}`;
  return normalizeInstanceOrigin(withScheme, options);
}

/** Default display name for an instance origin: strip one leading `api.`
 * label from the host (`https://api.noite.now` -> `noite.now`). */
export function defaultDisplayNameForOrigin(apiOrigin: string): string {
  const hostname = new URL(apiOrigin).hostname;
  return hostname.toLowerCase().startsWith("api.") ? hostname.slice(4) : hostname;
}

/** Parse + validate an RFC 8414 discovery document: issuer and every
 * endpoint must live on the instance origin itself. */
export function parseDiscovery(apiOrigin: string, body: unknown): DiscoveryMetadata {
  const origin = trimSlash(apiOrigin);
  if (typeof body !== "object" || body === null) {
    throw new ConsoleError(502, "discovery_invalid", "Discovery did not answer JSON.");
  }
  const doc = body as Record<string, unknown>;
  const issuer = typeof doc["issuer"] === "string" ? doc["issuer"] : "";
  if (issuer === "" || trimSlash(issuer) !== origin) {
    throw new ConsoleError(
      502,
      "issuer_mismatch",
      `Discovery issuer ${issuer || "(missing)"} is not this instance.`,
    );
  }
  const pick = (name: string): string => {
    const value = doc[name];
    if (typeof value !== "string" || value === "") {
      throw new ConsoleError(502, "discovery_invalid", `Discovery is missing ${name}.`);
    }
    let url: URL;
    try {
      url = new URL(value);
    } catch {
      throw new ConsoleError(502, "discovery_invalid", `Discovery ${name} is not a URL.`);
    }
    if (url.origin !== origin) {
      throw new ConsoleError(
        502,
        "endpoint_origin_mismatch",
        `Discovery ${name} points at another origin.`,
      );
    }
    return value;
  };
  return {
    issuer: origin,
    authorizationEndpoint: pick("authorization_endpoint"),
    tokenEndpoint: pick("token_endpoint"),
    revocationEndpoint: pick("revocation_endpoint"),
  };
}

export interface ConnectRuntimeOptions {
  db: D1Database;
  fetchImpl?: FetchLike;
  now?: () => number;
  /** Local development keeps loopback targets reachable. */
  allowLoopback: boolean;
  resolveHost?: HostResolver;
}

async function discoverInstance(
  apiOrigin: string,
  options: ConnectRuntimeOptions,
): Promise<DiscoveryMetadata> {
  if (!options.allowLoopback) {
    await assertPublicInstanceTarget(apiOrigin, options.resolveHost ?? resolveHostPublicDns);
  }
  const fetchImpl = options.fetchImpl ?? fetch;
  let response: Response;
  try {
    response = await fetchNoRedirect(fetchImpl, `${trimSlash(apiOrigin)}${DISCOVERY_PATH}`, {
      headers: { accept: "application/json" },
      credentials: "omit",
      cache: "no-store",
      signal: AbortSignal.timeout(10_000),
    });
  } catch {
    throw new ConsoleError(502, "discovery_unreachable", "Cannot reach the instance.");
  }
  if (!response.ok) {
    throw new ConsoleError(502, "discovery_failed", "Instance discovery failed.");
  }
  let body: unknown;
  try {
    body = await readJsonLimited(response);
  } catch {
    throw new ConsoleError(502, "discovery_invalid", "Discovery did not answer valid JSON.");
  }
  return parseDiscovery(apiOrigin, body);
}

/**
 * Discovery for sign-in: when the typed origin is not `api.<host>` and its
 * discovery fails, retry `https://api.<host>` so both `noite.now` and
 * `https://api.noite.now` work.
 */
export async function discoverSigninInstance(
  rawOrigin: string,
  options: ConnectRuntimeOptions,
): Promise<{ apiOrigin: string; metadata: DiscoveryMetadata }> {
  try {
    return {
      apiOrigin: rawOrigin,
      metadata: await discoverInstance(rawOrigin, options),
    };
  } catch (error) {
    let url: URL;
    try {
      url = new URL(rawOrigin);
    } catch {
      throw error;
    }
    if (url.hostname.toLowerCase().startsWith("api.")) {
      throw error;
    }
    const fallbackOrigin = `https://api.${url.host}`;
    return {
      apiOrigin: fallbackOrigin,
      metadata: await discoverInstance(fallbackOrigin, options),
    };
  }
}

export function buildAuthorizeUrl(input: {
  authorizationEndpoint: string;
  clientId: string;
  redirectUri: string;
  scope: string;
  state: string;
  challenge: string;
  prompt?: string;
  maxAge?: number;
}): string {
  const url = new URL(input.authorizationEndpoint);
  url.searchParams.set("response_type", "code");
  url.searchParams.set("client_id", input.clientId);
  url.searchParams.set("redirect_uri", input.redirectUri);
  url.searchParams.set("scope", input.scope);
  url.searchParams.set("resource", RESOURCE);
  url.searchParams.set("state", input.state);
  url.searchParams.set("code_challenge", input.challenge);
  url.searchParams.set("code_challenge_method", "S256");
  if (input.prompt !== undefined) {
    url.searchParams.set("prompt", input.prompt);
  }
  if (input.maxAge !== undefined) {
    url.searchParams.set("max_age", String(input.maxAge));
  }
  return url.toString();
}

async function createPendingAndAuthorize(
  options: ConnectRuntimeOptions,
  input: {
    consoleOrigin: string;
    ownerUserId: string | null;
    mode: PendingMode;
    returnTo: string | null;
    existingInstanceId: string | null;
    apiOrigin: string;
    displayName: string;
    kind: "connected" | "managed";
    metadata?: DiscoveryMetadata;
    prompt?: string;
    maxAge?: number;
  },
): Promise<{ authorizeUrl: string; state: string; expiresAt: number; nonce: string }> {
  const nowMs = (options.now ?? Date.now)();
  const metadata = input.metadata ?? (await discoverInstance(input.apiOrigin, options));
  await purgeExpiredPending(options.db, nowMs);
  const state = randomBase64Url(16);
  const nonce = randomBase64Url(24);
  const verifier = randomBase64Url(64);
  const challenge = await s256CodeChallenge(verifier);
  const redirectUri = redirectUriFor(input.consoleOrigin);
  return createPendingWithMetadata(options, {
    nowMs,
    state,
    nonce,
    verifier,
    challenge,
    redirectUri,
    scope: requestedScope(),
    metadata,
    input,
  });
}

async function createPendingWithMetadata(
  options: ConnectRuntimeOptions,
  context: {
    nowMs: number;
    state: string;
    nonce: string;
    verifier: string;
    challenge: string;
    redirectUri: string;
    scope: string;
    metadata: DiscoveryMetadata;
    input: {
      consoleOrigin: string;
      ownerUserId: string | null;
      mode: PendingMode;
      returnTo: string | null;
      existingInstanceId: string | null;
      apiOrigin: string;
      displayName: string;
      kind: "connected" | "managed";
      prompt?: string;
      maxAge?: number;
    };
  },
): Promise<{ authorizeUrl: string; state: string; expiresAt: number; nonce: string }> {
  const { input, metadata } = context;
  const clientId = clientIdFor(input.consoleOrigin);
  const expiresAt = context.nowMs + PENDING_TTL_MS;
  const pending: PendingRow = {
    state: context.state,
    owner_user_id: input.ownerUserId,
    mode: input.mode,
    return_to: input.returnTo,
    instance_id: input.existingInstanceId,
    api_origin: input.apiOrigin,
    issuer: metadata.issuer,
    authorization_endpoint: metadata.authorizationEndpoint,
    token_endpoint: metadata.tokenEndpoint,
    revocation_endpoint: metadata.revocationEndpoint,
    display_name: input.displayName,
    kind: input.kind,
    nonce: context.nonce,
    code_verifier: context.verifier,
    redirect_uri: context.redirectUri,
    client_id: clientId,
    scope: context.scope,
    created_at: context.nowMs,
    expires_at: expiresAt,
  };
  await insertPending(options.db, pending);
  return {
    authorizeUrl: buildAuthorizeUrl({
      authorizationEndpoint: metadata.authorizationEndpoint,
      clientId,
      redirectUri: context.redirectUri,
      scope: context.scope,
      state: context.state,
      challenge: context.challenge,
      prompt: input.prompt,
      maxAge: input.maxAge,
    }),
    state: context.state,
    expiresAt,
    nonce: context.nonce,
  };
}

export interface StartConnectInput {
  userId: string;
  consoleOrigin: string;
  rawUrl: string;
  displayName?: string;
}

export async function startConnect(
  options: ConnectRuntimeOptions,
  input: StartConnectInput,
): Promise<{ authorizeUrl: string; state: string; expiresAt: number; nonce: string }> {
  const apiOrigin = normalizeInstanceInput(input.rawUrl, {
    allowLoopback: options.allowLoopback,
  });
  const resolved = await discoverSigninInstance(apiOrigin, options);
  const displayName =
    input.displayName !== undefined && input.displayName.trim() !== ""
      ? input.displayName.trim()
      : defaultDisplayNameForOrigin(resolved.apiOrigin);
  return createPendingAndAuthorize(options, {
    consoleOrigin: input.consoleOrigin,
    ownerUserId: input.userId,
    mode: "connect",
    returnTo: "/instances",
    existingInstanceId: null,
    apiOrigin: resolved.apiOrigin,
    displayName,
    kind: "connected",
    metadata: resolved.metadata,
  });
}

export interface StartSigninInput {
  consoleOrigin: string;
  rawUrl: string;
  returnTo?: string | null;
}

export async function startSignin(
  options: ConnectRuntimeOptions,
  input: StartSigninInput,
): Promise<{ authorizeUrl: string; state: string; expiresAt: number; nonce: string }> {
  const apiOrigin = normalizeInstanceInput(input.rawUrl, {
    allowLoopback: options.allowLoopback,
  });
  const resolved = await discoverSigninInstance(apiOrigin, options);
  const nowMs = (options.now ?? Date.now)();
  await purgeExpiredPending(options.db, nowMs);
  const state = randomBase64Url(16);
  const nonce = randomBase64Url(24);
  const verifier = randomBase64Url(64);
  const challenge = await s256CodeChallenge(verifier);
  return createPendingWithMetadata(options, {
    nowMs,
    state,
    nonce,
    verifier,
    challenge,
    redirectUri: redirectUriFor(input.consoleOrigin),
    scope: requestedScope(),
    metadata: resolved.metadata,
    input: {
      consoleOrigin: input.consoleOrigin,
      ownerUserId: null,
      mode: "signin",
      returnTo: sanitizeReturnTo(input.returnTo, "/"),
      existingInstanceId: null,
      apiOrigin: resolved.apiOrigin,
      displayName: defaultDisplayNameForOrigin(resolved.apiOrigin),
      kind: "connected",
    },
  });
}

export async function startReconnect(
  options: ConnectRuntimeOptions,
  input: { userId: string; consoleOrigin: string; instanceId: string },
): Promise<{ authorizeUrl: string; state: string; expiresAt: number; nonce: string }> {
  const existing = await getOwnedInstance(options.db, input.instanceId, input.userId);
  if (existing === null) {
    throw new ConsoleError(404, "instance_not_found", "Instance not found.");
  }
  return createPendingAndAuthorize(options, {
    consoleOrigin: input.consoleOrigin,
    ownerUserId: input.userId,
    mode: "reconnect",
    returnTo: "/instances",
    existingInstanceId: existing.id,
    apiOrigin: existing.api_origin,
    displayName: existing.display_name,
    kind: existing.kind,
  });
}

export async function startStepup(
  options: ConnectRuntimeOptions,
  input: {
    userId: string;
    consoleOrigin: string;
    instanceId?: string | null;
    returnTo?: string | null;
  },
): Promise<{ authorizeUrl: string; state: string; expiresAt: number; nonce: string }> {
  const explicitId = input.instanceId ?? "";
  const existing =
    explicitId !== ""
      ? await getOwnedInstance(options.db, explicitId, input.userId)
      : await mostRecentlyUsedInstance(options.db, input.userId);
  if (existing === null) {
    throw new ConsoleError(
      404,
      "instance_not_found",
      explicitId !== "" ? "Instance not found." : "Connect an instance first.",
    );
  }
  const metadata: DiscoveryMetadata = {
    issuer: existing.issuer,
    authorizationEndpoint: existing.authorization_endpoint,
    tokenEndpoint: existing.token_endpoint,
    revocationEndpoint: existing.revocation_endpoint,
  };
  return createPendingAndAuthorize(options, {
    consoleOrigin: input.consoleOrigin,
    ownerUserId: input.userId,
    mode: "stepup",
    returnTo: sanitizeReturnTo(input.returnTo, "/instances"),
    existingInstanceId: existing.id,
    apiOrigin: existing.api_origin,
    displayName: existing.display_name,
    kind: existing.kind,
    metadata,
    prompt: "login",
    maxAge: 0,
  });
}

export interface CallbackValidationInput {
  pending: PendingRow | null;
  query: URLSearchParams;
  userId: string | null | undefined;
  /** Value of the HttpOnly browser-binding cookie set when the flow started. */
  nonceCookie: string | null;
  nowMs: number;
}

export function validateCallbackQuery(input: CallbackValidationInput): PendingRow {
  const { pending, query, userId, nonceCookie, nowMs } = input;
  const state = query.get("state") ?? "";
  if (pending === null || state === "" || pending.state !== state) {
    throw new ConsoleError(
      400,
      "state_mismatch",
      "The connection reply is not for this request. Start again.",
    );
  }
  if (pending.mode !== "signin") {
    if (userId === null || userId === undefined || userId === "") {
      throw new ConsoleError(401, "unauthenticated", "Sign in to the console first.");
    }
    if (pending.owner_user_id !== userId) {
      throw new ConsoleError(403, "forbidden", "This connection belongs to another account.");
    }
  }
  if (
    nonceCookie === null ||
    nonceCookie === "" ||
    !timingSafeEqualText(nonceCookie, pending.nonce)
  ) {
    throw new ConsoleError(
      400,
      "state_binding_mismatch",
      "The connection reply is not bound to this browser. Start again.",
    );
  }
  if (pending.expires_at <= nowMs) {
    throw new ConsoleError(400, "expired_state", "This connection request expired. Start again.");
  }
  const iss = query.get("iss");
  if (iss === null || trimSlash(iss) !== trimSlash(pending.issuer)) {
    throw new ConsoleError(400, "iss_mismatch", "The reply names another issuer. Start again.");
  }
  const error = query.get("error");
  if (error !== null && error !== "") {
    const description = query.get("error_description") || error;
    throw new ConsoleError(400, `oauth_${error}`, description);
  }
  const code = query.get("code") ?? "";
  if (code === "") {
    throw new ConsoleError(400, "missing_code", "The runner returned no authorization code.");
  }
  return pending;
}

export interface RunnerMe {
  principal: { id: string; name: string | null; admin: boolean };
  identity: { sub: string; email: string | null; name: string | null } | null;
  scopes: string[];
}

function nullableString(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

export function parseRunnerMe(body: unknown): RunnerMe {
  const unavailable = new ConsoleError(
    502,
    "identity_unavailable",
    "The instance did not describe the signed-in operator.",
  );
  if (typeof body !== "object" || body === null || Array.isArray(body)) {
    throw unavailable;
  }
  const record = body as Record<string, unknown>;
  const principalRaw = record["principal"];
  if (typeof principalRaw !== "object" || principalRaw === null || Array.isArray(principalRaw)) {
    throw unavailable;
  }
  const principal = principalRaw as Record<string, unknown>;
  const id = typeof principal["id"] === "string" ? principal["id"].trim() : "";
  if (id === "") {
    throw unavailable;
  }
  let identity: RunnerMe["identity"] = null;
  const identityRaw = record["identity"];
  if (identityRaw !== null && identityRaw !== undefined) {
    if (typeof identityRaw !== "object" || Array.isArray(identityRaw)) {
      throw unavailable;
    }
    const identityRecord = identityRaw as Record<string, unknown>;
    identity = {
      sub: typeof identityRecord["sub"] === "string" ? identityRecord["sub"] : "",
      email: nullableString(identityRecord["email"]),
      name: nullableString(identityRecord["name"]),
    };
  }
  return {
    principal: {
      id,
      name: nullableString(principal["name"]),
      admin: principal["admin"] === true,
    },
    identity,
    scopes: Array.isArray(record["scopes"])
      ? record["scopes"].filter((item): item is string => typeof item === "string")
      : [],
  };
}

export async function fetchRunnerMe(
  fetchImpl: FetchLike,
  apiOrigin: string,
  accessToken: string,
): Promise<RunnerMe> {
  const unavailable = (): ConsoleError =>
    new ConsoleError(
      502,
      "identity_unavailable",
      "The instance did not describe the signed-in operator.",
    );
  let response: Response;
  try {
    response = await fetchNoRedirect(fetchImpl, `${trimSlash(apiOrigin)}/api/v1/me`, {
      headers: {
        accept: "application/json",
        authorization: `Bearer ${accessToken}`,
      },
      credentials: "omit",
      cache: "no-store",
      signal: AbortSignal.timeout(15_000),
    });
  } catch {
    throw unavailable();
  }
  if (!response.ok) {
    await response.body?.cancel().catch(() => {});
    throw unavailable();
  }
  let body: unknown;
  try {
    body = await readJsonLimited(response);
  } catch {
    throw unavailable();
  }
  return parseRunnerMe(body);
}

export interface CompleteConnectInput {
  userId?: string | null;
  sessionId?: string | null;
  consoleOrigin: string;
  query: URLSearchParams;
  nonceCookie: string | null;
}

export interface CompleteConnectResult {
  mode: PendingMode;
  instanceId: string;
  reconnected: boolean;
  userId: string;
  returnTo: string | null;
  session: CreatedConsoleSession | null;
}

function parseAuthTimeSeconds(value: unknown): number | null {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 ? value : null;
}

function displayNameFor(me: RunnerMe, fallback: string): string {
  const principalName = me.principal.name?.trim() ?? "";
  if (principalName !== "") {
    return principalName;
  }
  const identityName = me.identity?.name?.trim() ?? "";
  if (identityName !== "") {
    return identityName;
  }
  const email = me.identity?.email?.trim() ?? "";
  if (email !== "") {
    return email;
  }
  return fallback;
}

export async function completeConnect(
  options: ConnectRuntimeOptions & { vaultKey: CryptoKey },
  input: CompleteConnectInput,
): Promise<CompleteConnectResult> {
  const nowMs = (options.now ?? Date.now)();
  const state = input.query.get("state") ?? "";
  const pending = state === "" ? null : await getPending(options.db, state);
  const userId = input.userId ?? null;
  let row: PendingRow;
  try {
    row = validateCallbackQuery({
      pending,
      query: input.query,
      userId,
      nonceCookie: input.nonceCookie,
      nowMs,
    });
  } catch (error) {
    if (pending !== null && error instanceof ConsoleError) {
      if (
        error.code === "expired_state" ||
        error.code === "iss_mismatch" ||
        error.code === "state_binding_mismatch" ||
        error.code === "missing_code" ||
        error.code.startsWith("oauth_")
      ) {
        await deletePending(options.db, pending.state);
      }
    }
    throw error;
  }
  const code = input.query.get("code") ?? "";
  if (!options.allowLoopback) {
    await assertPublicInstanceTarget(row.api_origin, options.resolveHost ?? resolveHostPublicDns);
  }
  const fetchImpl = options.fetchImpl ?? fetch;
  let response: Response;
  try {
    response = await fetchNoRedirect(fetchImpl, row.token_endpoint, {
      method: "POST",
      headers: {
        "content-type": "application/x-www-form-urlencoded",
        accept: "application/json",
      },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code,
        redirect_uri: row.redirect_uri,
        client_id: row.client_id,
        code_verifier: row.code_verifier,
        resource: RESOURCE,
      }).toString(),
      credentials: "omit",
      cache: "no-store",
      signal: AbortSignal.timeout(15_000),
    });
  } catch {
    throw new ConsoleError(
      502,
      "token_exchange_unreachable",
      "Cannot reach the instance token endpoint.",
    );
  }
  if (!response.ok) {
    await response.body?.cancel().catch(() => {});
    await deletePending(options.db, row.state);
    throw new ConsoleError(
      502,
      "token_exchange_failed",
      "The instance rejected the token exchange.",
    );
  }
  let token: {
    access_token?: unknown;
    refresh_token?: unknown;
    expires_in?: unknown;
    scope?: unknown;
    auth_time?: unknown;
  };
  try {
    token = (await readJsonLimited(response)) as typeof token;
  } catch {
    await deletePending(options.db, row.state);
    throw new ConsoleError(502, "token_exchange_invalid", "Token exchange did not answer JSON.");
  }
  if (typeof token.access_token !== "string" || token.access_token === "") {
    await deletePending(options.db, row.state);
    throw new ConsoleError(
      502,
      "token_exchange_invalid",
      "Token exchange returned no access token.",
    );
  }
  const accessToken = token.access_token;
  const refreshToken = typeof token.refresh_token === "string" ? token.refresh_token : "";
  if (refreshToken === "") {
    await deletePending(options.db, row.state);
    throw new ConsoleError(
      400,
      "offline_access_required",
      "Allow offline access so the console stays connected.",
    );
  }
  let me: RunnerMe;
  try {
    me = await fetchRunnerMe(fetchImpl, row.api_origin, accessToken);
  } catch (error) {
    await deletePending(options.db, row.state);
    throw error;
  }
  const expiresIn =
    typeof token.expires_in === "number" &&
    Number.isFinite(token.expires_in) &&
    token.expires_in > 0
      ? token.expires_in
      : 900;
  const grantedScope =
    typeof token.scope === "string" && token.scope.trim() !== "" ? token.scope.trim() : row.scope;
  const accessExpiresAt = nowMs + Math.floor(expiresIn * 1000);

  if (row.mode === "signin") {
    const authTime = parseAuthTimeSeconds(token.auth_time);
    if (authTime === null) {
      await deletePending(options.db, row.state);
      throw new ConsoleError(
        502,
        "token_exchange_invalid",
        "Token exchange returned no auth_time.",
      );
    }
    const existing = await getInstanceByOriginPrincipal(
      options.db,
      row.api_origin,
      me.principal.id,
    );
    if (existing !== null && existing.signin_enabled !== 1) {
      await deletePending(options.db, row.state);
      throw new ConsoleError(403, "signin_not_enabled", SIGNIN_NOT_ENABLED_MESSAGE);
    }
    let signedInInstanceId = existing === null ? crypto.randomUUID() : existing.id;
    let accessTokenEnc = await encryptToken(
      options.vaultKey,
      accessToken,
      signedInInstanceId,
      "access",
    );
    let refreshTokenEnc = await encryptToken(
      options.vaultKey,
      refreshToken,
      signedInInstanceId,
      "refresh",
    );
    let ownerUserId: string;
    let reconnected = existing !== null;
    if (existing !== null) {
      ownerUserId = existing.owner_user_id;
      const updated = await updateReconnectedInstance(options.db, {
        id: existing.id,
        ownerUserId,
        displayName: existing.display_name,
        issuer: row.issuer,
        authorizationEndpoint: row.authorization_endpoint,
        tokenEndpoint: row.token_endpoint,
        revocationEndpoint: row.revocation_endpoint,
        clientId: row.client_id,
        scope: grantedScope,
        accessTokenEnc,
        accessExpiresAt,
        refreshTokenEnc,
        now: nowMs,
      });
      if (!updated) {
        await deletePending(options.db, row.state);
        throw new ConsoleError(404, "instance_not_found", "Instance not found.");
      }
    } else {
      ownerUserId = crypto.randomUUID();
      const fallbackName = defaultDisplayNameForOrigin(row.api_origin);
      try {
        await insertUserAndInstance(
          options.db,
          {
            id: ownerUserId,
            display_name: displayNameFor(me, fallbackName),
            email: me.identity?.email ?? null,
            created_at: nowMs,
            last_seen_at: nowMs,
          },
          {
            id: signedInInstanceId,
            ownerUserId,
            principalId: me.principal.id,
            signinEnabled: true,
            kind: row.kind,
            displayName: row.display_name,
            apiOrigin: row.api_origin,
            issuer: row.issuer,
            authorizationEndpoint: row.authorization_endpoint,
            tokenEndpoint: row.token_endpoint,
            revocationEndpoint: row.revocation_endpoint,
            clientId: row.client_id,
            scope: grantedScope,
            accessTokenEnc,
            accessExpiresAt,
            refreshTokenEnc,
            now: nowMs,
          },
        );
      } catch (error) {
        const raced = await getInstanceByOriginPrincipal(
          options.db,
          row.api_origin,
          me.principal.id,
        );
        if (raced === null) {
          await deletePending(options.db, row.state);
          throw error;
        }
        if (raced.signin_enabled !== 1) {
          await deletePending(options.db, row.state);
          throw new ConsoleError(403, "signin_not_enabled", SIGNIN_NOT_ENABLED_MESSAGE);
        }
        ownerUserId = raced.owner_user_id;
        signedInInstanceId = raced.id;
        reconnected = true;
        accessTokenEnc = await encryptToken(
          options.vaultKey,
          accessToken,
          signedInInstanceId,
          "access",
        );
        refreshTokenEnc = await encryptToken(
          options.vaultKey,
          refreshToken,
          signedInInstanceId,
          "refresh",
        );
        const updated = await updateReconnectedInstance(options.db, {
          id: raced.id,
          ownerUserId,
          displayName: raced.display_name,
          issuer: row.issuer,
          authorizationEndpoint: row.authorization_endpoint,
          tokenEndpoint: row.token_endpoint,
          revocationEndpoint: row.revocation_endpoint,
          clientId: row.client_id,
          scope: grantedScope,
          accessTokenEnc,
          accessExpiresAt,
          refreshTokenEnc,
          now: nowMs,
        });
        if (!updated) {
          await deletePending(options.db, row.state);
          throw new ConsoleError(404, "instance_not_found", "Instance not found.");
        }
      }
    }
    if (input.sessionId !== null && input.sessionId !== undefined && input.sessionId !== "") {
      await deleteConsoleSessionById(options.db, input.sessionId);
    }
    const freshAuthAt = Math.min(authTime * 1000, nowMs);
    const session = await createConsoleSession(options.db, ownerUserId, nowMs, {
      freshAuthAt,
      freshAuthInstanceId: signedInInstanceId,
    });
    await deletePending(options.db, row.state);
    return {
      mode: "signin",
      instanceId: signedInInstanceId,
      reconnected,
      userId: ownerUserId,
      returnTo: row.return_to ?? "/instances",
      session,
    };
  }

  const instanceId = row.instance_id ?? crypto.randomUUID();
  const accessTokenEnc = await encryptToken(options.vaultKey, accessToken, instanceId, "access");
  const refreshTokenEnc = await encryptToken(options.vaultKey, refreshToken, instanceId, "refresh");

  if (userId === null || userId === "") {
    await deletePending(options.db, row.state);
    throw new ConsoleError(401, "unauthenticated", "Sign in to the console first.");
  }

  if (row.mode === "connect") {
    const existing = await getInstanceByOriginPrincipal(
      options.db,
      row.api_origin,
      me.principal.id,
    );
    if (existing !== null && existing.owner_user_id !== userId) {
      await deletePending(options.db, row.state);
      throw new ConsoleError(
        409,
        "instance_claimed",
        "This instance is already connected to another console account.",
      );
    }
    if (existing !== null) {
      const updated = await updateReconnectedInstance(options.db, {
        id: existing.id,
        ownerUserId: userId,
        displayName: row.display_name,
        issuer: row.issuer,
        authorizationEndpoint: row.authorization_endpoint,
        tokenEndpoint: row.token_endpoint,
        revocationEndpoint: row.revocation_endpoint,
        clientId: row.client_id,
        scope: grantedScope,
        accessTokenEnc,
        accessExpiresAt,
        refreshTokenEnc,
        now: nowMs,
      });
      if (!updated) {
        await deletePending(options.db, row.state);
        throw new ConsoleError(404, "instance_not_found", "Instance not found.");
      }
      await deletePending(options.db, row.state);
      return {
        mode: "connect",
        instanceId: existing.id,
        reconnected: true,
        userId,
        returnTo: row.return_to,
        session: null,
      };
    }
    await insertConnectedInstance(options.db, {
      id: instanceId,
      ownerUserId: userId,
      principalId: me.principal.id,
      signinEnabled: false,
      kind: row.kind,
      displayName: row.display_name,
      apiOrigin: row.api_origin,
      issuer: row.issuer,
      authorizationEndpoint: row.authorization_endpoint,
      tokenEndpoint: row.token_endpoint,
      revocationEndpoint: row.revocation_endpoint,
      clientId: row.client_id,
      scope: grantedScope,
      accessTokenEnc,
      accessExpiresAt,
      refreshTokenEnc,
      now: nowMs,
    });
    await deletePending(options.db, row.state);
    return {
      mode: "connect",
      instanceId,
      reconnected: false,
      userId,
      returnTo: row.return_to,
      session: null,
    };
  }

  const existing = row.instance_id === null ? null : await getInstance(options.db, row.instance_id);
  if (existing === null) {
    await deletePending(options.db, row.state);
    throw new ConsoleError(404, "instance_not_found", "Instance not found.");
  }
  if (existing.owner_user_id !== userId) {
    await deletePending(options.db, row.state);
    throw new ConsoleError(403, "forbidden", "This connection belongs to another account.");
  }
  if (existing.principal_id !== me.principal.id) {
    await deletePending(options.db, row.state);
    throw new ConsoleError(
      409,
      "principal_mismatch",
      "This connection belongs to a different operator identity.",
    );
  }

  if (row.mode === "stepup") {
    const authTime = parseAuthTimeSeconds(token.auth_time);
    const pendingCreatedAtSeconds = Math.floor(row.created_at / 1000);
    if (authTime === null || authTime < pendingCreatedAtSeconds) {
      await deletePending(options.db, row.state);
      throw new ConsoleError(
        400,
        "stale_auth",
        "This verification is stale. Verify with your passkey again.",
      );
    }
    if (input.sessionId === null || input.sessionId === undefined || input.sessionId === "") {
      await deletePending(options.db, row.state);
      throw new ConsoleError(401, "unauthenticated", "Sign in to the console first.");
    }
    const updated = await updateReconnectedInstance(options.db, {
      id: existing.id,
      ownerUserId: userId,
      displayName: existing.display_name,
      issuer: row.issuer,
      authorizationEndpoint: row.authorization_endpoint,
      tokenEndpoint: row.token_endpoint,
      revocationEndpoint: row.revocation_endpoint,
      clientId: row.client_id,
      scope: grantedScope,
      accessTokenEnc,
      accessExpiresAt,
      refreshTokenEnc,
      now: nowMs,
    });
    if (!updated) {
      await deletePending(options.db, row.state);
      throw new ConsoleError(404, "instance_not_found", "Instance not found.");
    }
    await markSessionFresh(options.db, input.sessionId, userId, nowMs, existing.id);
    await deletePending(options.db, row.state);
    return {
      mode: "stepup",
      instanceId: existing.id,
      reconnected: true,
      userId,
      returnTo: row.return_to ?? "/instances",
      session: null,
    };
  }

  if (row.mode === "reconnect") {
    const updated = await updateReconnectedInstance(options.db, {
      id: existing.id,
      ownerUserId: userId,
      displayName: row.display_name,
      issuer: row.issuer,
      authorizationEndpoint: row.authorization_endpoint,
      tokenEndpoint: row.token_endpoint,
      revocationEndpoint: row.revocation_endpoint,
      clientId: row.client_id,
      scope: grantedScope,
      accessTokenEnc,
      accessExpiresAt,
      refreshTokenEnc,
      now: nowMs,
    });
    if (!updated) {
      await deletePending(options.db, row.state);
      throw new ConsoleError(404, "instance_not_found", "Instance not found.");
    }
    await deletePending(options.db, row.state);
    return {
      mode: "reconnect",
      instanceId: existing.id,
      reconnected: true,
      userId,
      returnTo: row.return_to,
      session: null,
    };
  }

  await deletePending(options.db, row.state);
  throw new ConsoleError(400, "invalid_mode", "Unsupported authorization flow.");
}

export interface DisconnectResult {
  instance: InstanceRow | null;
  signedOut: boolean;
}

/** Revoke the refresh token best-effort and delete a user-initiated
 * connection; disconnecting the user's only instance deletes the console
 * account and all of its sessions. The last sign-in instance stays while
 * other instances remain. */
export async function disconnectInstance(
  options: ConnectRuntimeOptions & { vaultKey: CryptoKey },
  input: { userId: string; instanceId: string },
): Promise<DisconnectResult> {
  const existing = await getOwnedInstance(options.db, input.instanceId, input.userId);
  if (existing === null) {
    throw new ConsoleError(404, "instance_not_found", "Instance not found.");
  }
  const owned = await listInstances(options.db, input.userId);
  const lastOnly = owned.length <= 1;
  if (!lastOnly && existing.signin_enabled === 1) {
    const enabledCount = owned.filter((row) => row.signin_enabled === 1).length;
    if (enabledCount <= 1) {
      throw new ConsoleError(
        409,
        "last_signin_instance",
        "Enable sign-in on another instance before disconnecting the last sign-in instance.",
      );
    }
  }
  if (existing.refresh_token_enc !== null) {
    try {
      const refreshToken = await decryptToken(
        options.vaultKey,
        existing.refresh_token_enc,
        existing.id,
        "refresh",
      );
      const fetchImpl = options.fetchImpl ?? fetch;
      await fetchNoRedirect(fetchImpl, existing.revocation_endpoint, {
        method: "POST",
        headers: {
          "content-type": "application/x-www-form-urlencoded",
          accept: "application/json",
        },
        body: new URLSearchParams({
          token: refreshToken,
          token_type_hint: "refresh_token",
          client_id: existing.client_id,
        }).toString(),
        credentials: "omit",
        cache: "no-store",
        signal: AbortSignal.timeout(5000),
      });
    } catch {
      // Revocation is best-effort: the console still drops its tokens.
    }
  }
  if (lastOnly) {
    await deleteConsoleUser(options.db, input.userId, existing.id);
    return { instance: null, signedOut: true };
  }
  const deleted = await deleteInstanceRow(options.db, existing.id, input.userId);
  if (!deleted) {
    throw new ConsoleError(404, "instance_not_found", "Instance not found.");
  }
  return { instance: null, signedOut: false };
}

export interface SetInstanceSigninInput {
  userId: string;
  instanceId: string;
  enabled: boolean;
}

/** Toggle whether an owned instance is a sign-in key. The last enabled
 * instance cannot be disabled. Fresh-auth binding is enforced by the route. */
export async function setInstanceSignin(
  options: { db: D1Database; now?: () => number },
  input: SetInstanceSigninInput,
): Promise<InstanceRow> {
  const owned = await listInstances(options.db, input.userId);
  const existing = owned.find((row) => row.id === input.instanceId);
  if (existing === undefined) {
    throw new ConsoleError(404, "instance_not_found", "Instance not found.");
  }
  if (!input.enabled && existing.signin_enabled === 1) {
    const enabledCount = owned.filter((row) => row.signin_enabled === 1).length;
    if (enabledCount <= 1) {
      throw new ConsoleError(
        409,
        "last_signin_instance",
        "Enable sign-in on another instance before disabling the last sign-in instance.",
      );
    }
  }
  const nowMs = (options.now ?? Date.now)();
  const updated = await setInstanceSigninEnabled(
    options.db,
    existing.id,
    input.userId,
    input.enabled,
    nowMs,
  );
  if (!updated) {
    throw new ConsoleError(404, "instance_not_found", "Instance not found.");
  }
  return {
    ...existing,
    signin_enabled: input.enabled ? 1 : 0,
    updated_at: nowMs,
  };
}
