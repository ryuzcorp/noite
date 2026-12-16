// Instance connect flow (OAuth 2.1 authorization code + PKCE, server-side):
// URL validation + SSRF fencing, runner discovery, pending state storage,
// authorize URL construction, callback validation, token exchange, and
// encrypted token persistence.

import { SCOPES } from "../scopes.ts";
import { ConsoleError } from "./errors.ts";
import { fetchNoRedirect, type FetchLike } from "./http.ts";
import {
  assertPublicInstanceTarget,
  isLoopbackOrigin,
  normalizeInstanceOrigin,
  resolveHostPublicDns,
  type HostResolver,
} from "./origins.ts";
import {
  deletePending,
  disconnectInstanceRow,
  getPending,
  getOwnedInstance,
  insertConnectedInstance,
  insertPending,
  purgeExpiredPending,
  updateReconnectedInstance,
  type InstanceRow,
  type PendingRow,
} from "./store.ts";
import { decryptToken, encryptToken, randomBase64Url, s256CodeChallenge } from "./vault.ts";
import { timingSafeEqualText } from "./bootstrap.ts";

export type { FetchLike } from "./http.ts";

export const DISCOVERY_PATH = "/.well-known/oauth-authorization-server";
export const RESOURCE = "noite:instance";
export const CONSOLE_CLIENT_ID = "https://app.noite.now";
export const DEV_CLIENT_ID = "http://localhost";
export const PENDING_TTL_MS = 10 * 60 * 1000;
export const OAUTH_NONCE_COOKIE = "noite_oauth_nonce";
export const PENDING_TTL_SECONDS = Math.floor(PENDING_TTL_MS / 1000);

export interface DiscoveryMetadata {
  issuer: string;
  authorizationEndpoint: string;
  tokenEndpoint: string;
  revocationEndpoint: string;
}

function trimSlash(value: string): string {
  return value.endsWith("/") ? value.slice(0, -1) : value;
}

/** Short-lived HttpOnly, SameSite=Lax cookie binding the connect round-trip
 * to the browser that started it. Host-only; Secure on https origins. */
export function serializeOAuthNonceCookie(consoleOrigin: string, nonce: string): string {
  const secure = consoleOrigin.startsWith("https://") ? "; Secure" : "";
  return `${OAUTH_NONCE_COOKIE}=${nonce}; Path=/oauth/callback; HttpOnly; SameSite=Lax; Max-Age=${PENDING_TTL_SECONDS}${secure}`;
}

export function clearOAuthNonceCookie(consoleOrigin: string): string {
  const secure = consoleOrigin.startsWith("https://") ? "; Secure" : "";
  return `${OAUTH_NONCE_COOKIE}=; Path=/oauth/callback; HttpOnly; SameSite=Lax; Max-Age=0${secure}`;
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
  } catch (error) {
    throw new ConsoleError(
      502,
      "discovery_unreachable",
      error instanceof Error
        ? `Cannot reach the instance: ${error.message}`
        : "Cannot reach the instance.",
    );
  }
  if (!response.ok) {
    throw new ConsoleError(
      502,
      "discovery_failed",
      `Instance discovery answered ${response.status}.`,
    );
  }
  let body: unknown;
  try {
    body = await response.json();
  } catch {
    throw new ConsoleError(502, "discovery_invalid", "Discovery did not answer JSON.");
  }
  return parseDiscovery(apiOrigin, body);
}

export function buildAuthorizeUrl(input: {
  authorizationEndpoint: string;
  clientId: string;
  redirectUri: string;
  scope: string;
  state: string;
  challenge: string;
}): string {
  const params = new URLSearchParams();
  params.set("response_type", "code");
  params.set("client_id", input.clientId);
  params.set("redirect_uri", input.redirectUri);
  params.set("scope", input.scope);
  params.set("resource", RESOURCE);
  params.set("state", input.state);
  params.set("code_challenge", input.challenge);
  params.set("code_challenge_method", "S256");
  return `${input.authorizationEndpoint}?${params.toString()}`;
}

async function createPendingAndAuthorize(
  options: ConnectRuntimeOptions,
  input: {
    userId: string;
    consoleOrigin: string;
    existingInstanceId: string | null;
    apiOrigin: string;
    displayName: string;
    kind: "connected" | "managed";
  },
): Promise<{ authorizeUrl: string; state: string; expiresAt: number; nonce: string }> {
  const nowMs = (options.now ?? Date.now)();
  const metadata = await discoverInstance(input.apiOrigin, options);
  await purgeExpiredPending(options.db, nowMs);
  const state = randomBase64Url(16);
  const nonce = randomBase64Url(24);
  const verifier = randomBase64Url(64);
  const challenge = await s256CodeChallenge(verifier);
  const redirectUri = redirectUriFor(input.consoleOrigin);
  const clientId = clientIdFor(input.consoleOrigin);
  const scope = requestedScope();
  const expiresAt = nowMs + PENDING_TTL_MS;
  const pending: PendingRow = {
    state,
    owner_user_id: input.userId,
    instance_id: input.existingInstanceId,
    api_origin: input.apiOrigin,
    issuer: metadata.issuer,
    authorization_endpoint: metadata.authorizationEndpoint,
    token_endpoint: metadata.tokenEndpoint,
    revocation_endpoint: metadata.revocationEndpoint,
    display_name: input.displayName,
    kind: input.kind,
    nonce,
    code_verifier: verifier,
    redirect_uri: redirectUri,
    client_id: clientId,
    scope,
    created_at: nowMs,
    expires_at: expiresAt,
  };
  await insertPending(options.db, pending);
  return {
    authorizeUrl: buildAuthorizeUrl({
      authorizationEndpoint: metadata.authorizationEndpoint,
      clientId,
      redirectUri,
      scope,
      state,
      challenge,
    }),
    state,
    expiresAt,
    nonce,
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
  const apiOrigin = normalizeInstanceOrigin(input.rawUrl, {
    allowLoopback: options.allowLoopback,
  });
  const displayName =
    input.displayName !== undefined && input.displayName.trim() !== ""
      ? input.displayName.trim()
      : new URL(apiOrigin).hostname;
  return createPendingAndAuthorize(options, {
    userId: input.userId,
    consoleOrigin: input.consoleOrigin,
    existingInstanceId: null,
    apiOrigin,
    displayName,
    kind: "connected",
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
    userId: input.userId,
    consoleOrigin: input.consoleOrigin,
    existingInstanceId: existing.id,
    apiOrigin: existing.api_origin,
    displayName: existing.display_name,
    kind: existing.kind,
  });
}

export interface CallbackValidationInput {
  pending: PendingRow | null;
  query: URLSearchParams;
  userId: string;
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
      "The connect reply is not for this request. Start again.",
    );
  }
  if (pending.owner_user_id !== userId) {
    throw new ConsoleError(403, "forbidden", "This connection belongs to another account.");
  }
  if (
    nonceCookie === null ||
    nonceCookie === "" ||
    !timingSafeEqualText(nonceCookie, pending.nonce)
  ) {
    throw new ConsoleError(
      400,
      "state_binding_mismatch",
      "The connect reply is not bound to this browser. Start again.",
    );
  }
  if (pending.expires_at <= nowMs) {
    throw new ConsoleError(400, "expired_state", "This connection request expired. Start again.");
  }
  const iss = query.get("iss");
  if (iss !== null && trimSlash(iss) !== trimSlash(pending.issuer)) {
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

export interface CompleteConnectInput {
  userId: string;
  consoleOrigin: string;
  query: URLSearchParams;
  nonceCookie: string | null;
}

export interface CompleteConnectResult {
  instanceId: string;
  reconnected: boolean;
}

export async function completeConnect(
  options: ConnectRuntimeOptions & { vaultKey: CryptoKey },
  input: CompleteConnectInput,
): Promise<CompleteConnectResult> {
  const nowMs = (options.now ?? Date.now)();
  const state = input.query.get("state") ?? "";
  const pending = state === "" ? null : await getPending(options.db, state);
  let row: PendingRow;
  try {
    row = validateCallbackQuery({
      pending,
      query: input.query,
      userId: input.userId,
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
  } catch (error) {
    throw new ConsoleError(
      502,
      "token_exchange_unreachable",
      error instanceof Error
        ? `Cannot reach the instance token endpoint: ${error.message}`
        : "Cannot reach the instance token endpoint.",
    );
  }
  if (!response.ok) {
    await deletePending(options.db, row.state);
    let description = `Token exchange answered ${response.status}.`;
    try {
      const body = (await response.json()) as { error?: unknown; error_description?: unknown };
      if (typeof body.error_description === "string" && body.error_description !== "") {
        description = body.error_description;
      } else if (typeof body.error === "string" && body.error !== "") {
        description = body.error;
      }
    } catch {
      // Keep the status-derived description.
    }
    throw new ConsoleError(502, "token_exchange_failed", description);
  }
  let token: {
    access_token?: unknown;
    refresh_token?: unknown;
    expires_in?: unknown;
    scope?: unknown;
  };
  try {
    token = (await response.json()) as typeof token;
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
  if (typeof token.refresh_token !== "string" || token.refresh_token === "") {
    await deletePending(options.db, row.state);
    throw new ConsoleError(
      400,
      "offline_access_required",
      "Allow offline access so the console stays connected.",
    );
  }
  const expiresIn =
    typeof token.expires_in === "number" &&
    Number.isFinite(token.expires_in) &&
    token.expires_in > 0
      ? token.expires_in
      : 900;
  const grantedScope =
    typeof token.scope === "string" && token.scope.trim() !== "" ? token.scope.trim() : row.scope;
  const instanceId = row.instance_id ?? crypto.randomUUID();
  const accessTokenEnc = await encryptToken(options.vaultKey, token.access_token, instanceId);
  const refreshTokenEnc = await encryptToken(options.vaultKey, token.refresh_token, instanceId);
  const accessExpiresAt = nowMs + Math.floor(expiresIn * 1000);
  if (row.instance_id === null) {
    await insertConnectedInstance(options.db, {
      id: instanceId,
      ownerUserId: input.userId,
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
    return { instanceId, reconnected: false };
  }
  const updated = await updateReconnectedInstance(options.db, {
    id: row.instance_id,
    ownerUserId: input.userId,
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
  return { instanceId, reconnected: true };
}

/** Best-effort refresh-token revocation at the runner, then clear the vault
 * and mark the instance needs_reconnect. */
export async function disconnectInstance(
  options: ConnectRuntimeOptions & { vaultKey: CryptoKey },
  input: { userId: string; instanceId: string },
): Promise<InstanceRow> {
  const existing = await getOwnedInstance(options.db, input.instanceId, input.userId);
  if (existing === null) {
    throw new ConsoleError(404, "instance_not_found", "Instance not found.");
  }
  if (existing.refresh_token_enc !== null) {
    try {
      const refreshToken = await decryptToken(
        options.vaultKey,
        existing.refresh_token_enc,
        existing.id,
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
  const nowMs = (options.now ?? Date.now)();
  const cleared = await disconnectInstanceRow(options.db, existing.id, input.userId, nowMs);
  if (!cleared) {
    throw new ConsoleError(404, "instance_not_found", "Instance not found.");
  }
  return {
    ...existing,
    access_token_enc: null,
    access_expires_at: null,
    refresh_token_enc: null,
    refresh_lease_until: null,
    refresh_lease_owner: null,
    status: "needs_reconnect",
    status_message: "Disconnected",
    updated_at: nowMs,
  };
}
