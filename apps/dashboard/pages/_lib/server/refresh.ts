// Single-flight OAuth token refresh across Worker isolates. The refresh
// token is rotating and single-use; reusing a rotated token makes the runner
// kill the whole family. A D1 compare-and-swap lease
// (`refresh_lease_until` / `refresh_lease_owner`) elects one refresher;
// other requests wait briefly, re-read the row, and pick up the new access
// token (or take over once an expired lease is free).

import { RESOURCE } from "./connect.ts";
import { ConsoleError } from "./errors.ts";
import { fetchNoRedirect, readJsonLimited } from "./http.ts";
import { getInstance, type InstanceRow } from "./store.ts";
import { decryptToken, encryptToken, randomBase64Url } from "./vault.ts";

export const ACCESS_REFRESH_SKEW_MS = 60_000;
export const DEFAULT_LEASE_TTL_MS = 30_000;
export const DEFAULT_LEASE_WAIT_MS = 12_000;
export const DEFAULT_POLL_MS = 50;
const REFRESH_HTTP_TIMEOUT_MS = 8_000;
const REFRESH_LEASE_SAFETY_MARGIN_MS = 1_000;

export interface RefreshOptions {
  db: D1Database;
  vaultKey: CryptoKey;
  fetchImpl?: typeof fetch;
  now?: () => number;
  sleep?: (ms: number) => Promise<void>;
  leaseTtlMs?: number;
  leaseWaitMs?: number;
  pollMs?: number;
}

export interface EnsureTokenOptions {
  /** The access token that just got a 401: force a refresh unless another
   * request already replaced it. */
  staleAccessToken?: string;
}

export interface AccessTokenResult {
  accessToken: string;
  instance: InstanceRow;
}

function markNeedsReconnect(
  db: D1Database,
  id: string,
  message: string,
  nowMs: number,
  leaseOwner?: string,
): Promise<D1Result> {
  if (leaseOwner !== undefined) {
    return db
      .prepare(
        `UPDATE instance SET status = 'needs_reconnect', status_message = ?,
           access_token_enc = NULL, access_expires_at = NULL, refresh_token_enc = NULL,
           refresh_lease_until = NULL, refresh_lease_owner = NULL, updated_at = ?
         WHERE id = ? AND refresh_lease_owner = ?`,
      )
      .bind(message, nowMs, id, leaseOwner)
      .run();
  }
  return db
    .prepare(
      `UPDATE instance SET status = 'needs_reconnect', status_message = ?,
         access_token_enc = NULL, access_expires_at = NULL, refresh_token_enc = NULL,
         refresh_lease_until = NULL, refresh_lease_owner = NULL, updated_at = ?
       WHERE id = ?`,
    )
    .bind(message, nowMs, id)
    .run();
}

async function releaseLease(db: D1Database, id: string, owner: string): Promise<void> {
  await db
    .prepare(
      `UPDATE instance
       SET refresh_lease_until = NULL, refresh_lease_owner = NULL
       WHERE id = ? AND refresh_lease_owner = ?`,
    )
    .bind(id, owner)
    .run();
}

async function decryptStoredAccess(vaultKey: CryptoKey, row: InstanceRow): Promise<string | null> {
  if (row.access_token_enc === null) {
    return null;
  }
  try {
    return await decryptToken(vaultKey, row.access_token_enc, row.id, "access");
  } catch {
    return null;
  }
}

async function refreshAsLeader(
  options: RefreshOptions,
  instanceId: string,
  leaseOwner: string,
  leaseUntil: number,
  staleAccessToken?: string,
): Promise<AccessTokenResult> {
  const { db, vaultKey } = options;
  const now = options.now ?? Date.now;
  const fetchImpl = options.fetchImpl ?? fetch;
  let cleared = false;

  try {
    const row = await getInstance(db, instanceId);
    if (row === null) {
      throw new ConsoleError(404, "instance_not_found", "Instance not found.");
    }
    if (row.status === "needs_reconnect" || row.refresh_token_enc === null) {
      throw new ConsoleError(
        409,
        "needs_reconnect",
        row.status_message ?? "This instance needs to be reconnected.",
      );
    }

    // Another request may have finished a refresh between our first read
    // and winning the lease.
    if (
      row.access_token_enc !== null &&
      row.access_expires_at !== null &&
      row.access_expires_at - now() > ACCESS_REFRESH_SKEW_MS
    ) {
      const current = await decryptStoredAccess(vaultKey, row);
      if (current !== null && (staleAccessToken === undefined || current !== staleAccessToken)) {
        cleared = true;
        await releaseLease(db, instanceId, leaseOwner);
        return { accessToken: current, instance: row };
      }
      if (current === null) {
        await markNeedsReconnect(
          db,
          instanceId,
          "Stored access token is unreadable.",
          now(),
          leaseOwner,
        );
        cleared = true;
        throw new ConsoleError(409, "needs_reconnect", "This instance needs to be reconnected.");
      }
    }

    let refreshToken: string;
    try {
      refreshToken = await decryptToken(vaultKey, row.refresh_token_enc, instanceId, "refresh");
    } catch {
      await markNeedsReconnect(
        db,
        instanceId,
        "Stored refresh token is unreadable.",
        now(),
        leaseOwner,
      );
      cleared = true;
      throw new ConsoleError(409, "needs_reconnect", "This instance needs to be reconnected.");
    }

    // Keep a margin before the lease ends, scaled down for short leases.
    const leaseTtl = options.leaseTtlMs ?? DEFAULT_LEASE_TTL_MS;
    const margin = Math.min(REFRESH_LEASE_SAFETY_MARGIN_MS, Math.floor(leaseTtl / 4));
    const remainingMs = leaseUntil - margin - now();
    if (remainingMs <= 0) {
      // The lease ran out before the request could start: another isolate may
      // already own it. Presenting the token now risks a reuse kill. The
      // finally block releases the lease; the stored token stays valid.
      throw new ConsoleError(503, "refresh_busy", "The instance connection is refreshing. Retry.");
    }
    const timeoutMs = Math.min(REFRESH_HTTP_TIMEOUT_MS, remainingMs);
    let response: Response;
    try {
      response = await fetchNoRedirect(fetchImpl, row.token_endpoint, {
        method: "POST",
        headers: {
          "content-type": "application/x-www-form-urlencoded",
          accept: "application/json",
        },
        body: new URLSearchParams({
          grant_type: "refresh_token",
          refresh_token: refreshToken,
          client_id: row.client_id,
          resource: RESOURCE,
        }).toString(),
        credentials: "omit",
        cache: "no-store",
        signal: AbortSignal.timeout(timeoutMs),
      });
    } catch {
      // The request may have reached the runner and rotated the refresh
      // token: never reuse the stored token. Clear the vault and require a
      // fresh passkey reconnect.
      const message = "Connection lost during token refresh. Reconnect the instance.";
      await markNeedsReconnect(db, instanceId, message, now(), leaseOwner);
      cleared = true;
      throw new ConsoleError(409, "needs_reconnect", message);
    }

    if (!response.ok) {
      let oauthError = "";
      try {
        const body = (await readJsonLimited(response)) as { error?: unknown };
        if (typeof body.error === "string") {
          oauthError = body.error;
        }
      } catch {
        // Non-JSON or oversized error body.
      }
      // Never retry with the same refresh token: a token-endpoint failure
      // clears the vault and asks for a reconnect.
      const message =
        oauthError === "invalid_grant"
          ? "Refresh token was rejected. Reconnect the instance."
          : "Token refresh was rejected. Reconnect the instance.";
      await markNeedsReconnect(db, instanceId, message, now(), leaseOwner);
      cleared = true;
      throw new ConsoleError(409, "needs_reconnect", message);
    }

    let token: {
      access_token?: unknown;
      refresh_token?: unknown;
      expires_in?: unknown;
      scope?: unknown;
    };
    let parseFailed = false;
    try {
      token = (await readJsonLimited(response)) as typeof token;
    } catch {
      parseFailed = true;
      token = {};
    }
    if (parseFailed || typeof token.access_token !== "string" || token.access_token === "") {
      await markNeedsReconnect(
        db,
        instanceId,
        "Token refresh returned an invalid response. Reconnect the instance.",
        now(),
        leaseOwner,
      );
      cleared = true;
      throw new ConsoleError(
        409,
        "needs_reconnect",
        "Token refresh returned an invalid response. Reconnect the instance.",
      );
    }
    const nextRefreshToken =
      typeof token.refresh_token === "string" && token.refresh_token !== ""
        ? token.refresh_token
        : refreshToken;
    const expiresIn =
      typeof token.expires_in === "number" &&
      Number.isFinite(token.expires_in) &&
      token.expires_in > 0
        ? token.expires_in
        : 900;
    const nowMs = now();
    const accessTokenEnc = await encryptToken(vaultKey, token.access_token, instanceId, "access");
    const refreshTokenEnc = await encryptToken(vaultKey, nextRefreshToken, instanceId, "refresh");
    const scope = typeof token.scope === "string" ? token.scope.trim() : "";
    const updateNow = now();
    const updated = await db
      .prepare(
        `UPDATE instance SET
           access_token_enc = ?, access_expires_at = ?, refresh_token_enc = ?,
           scope = CASE WHEN ? <> '' THEN ? ELSE scope END,
           status = 'ok', status_message = NULL,
           refresh_lease_until = NULL, refresh_lease_owner = NULL,
           updated_at = ?
         WHERE id = ? AND refresh_lease_owner = ? AND refresh_lease_until > ?`,
      )
      .bind(
        accessTokenEnc,
        nowMs + Math.floor(expiresIn * 1000),
        refreshTokenEnc,
        scope,
        scope,
        updateNow,
        instanceId,
        leaseOwner,
        updateNow,
      )
      .run();
    if ((updated.meta.changes ?? 0) !== 1) {
      throw new ConsoleError(
        503,
        "refresh_lease_lost",
        "Another request took over the token refresh; try again.",
      );
    }
    cleared = true;
    return {
      accessToken: token.access_token,
      instance: {
        ...row,
        access_token_enc: accessTokenEnc,
        access_expires_at: nowMs + Math.floor(expiresIn * 1000),
        refresh_token_enc: refreshTokenEnc,
        scope: scope === "" ? row.scope : scope,
        status: "ok",
        status_message: null,
        refresh_lease_until: null,
        refresh_lease_owner: null,
        updated_at: updateNow,
      },
    };
  } finally {
    if (!cleared) {
      await releaseLease(db, instanceId, leaseOwner).catch(() => {});
    }
  }
}

/**
 * Return a usable access token for an instance, refreshing it when it is
 * within 60 s of expiry (or when `staleAccessToken` is no longer current).
 */
export async function ensureAccessToken(
  options: RefreshOptions,
  instanceId: string,
  ensure: EnsureTokenOptions = {},
): Promise<AccessTokenResult> {
  const { db, vaultKey } = options;
  const now = options.now ?? Date.now;
  const sleep =
    options.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)));
  const leaseTtl = options.leaseTtlMs ?? DEFAULT_LEASE_TTL_MS;
  const leaseWait = options.leaseWaitMs ?? DEFAULT_LEASE_WAIT_MS;
  const pollMs = options.pollMs ?? DEFAULT_POLL_MS;
  const deadline = now() + leaseWait;
  const stale = ensure.staleAccessToken;

  for (;;) {
    const row = await getInstance(db, instanceId);
    if (row === null) {
      throw new ConsoleError(404, "instance_not_found", "Instance not found.");
    }
    if (row.status === "needs_reconnect" || row.refresh_token_enc === null) {
      throw new ConsoleError(
        409,
        "needs_reconnect",
        row.status_message ?? "This instance needs to be reconnected.",
      );
    }
    if (
      row.access_token_enc !== null &&
      row.access_expires_at !== null &&
      row.access_expires_at - now() > ACCESS_REFRESH_SKEW_MS
    ) {
      try {
        const current = await decryptToken(vaultKey, row.access_token_enc, instanceId, "access");
        if (stale === undefined || current !== stale) {
          return { accessToken: current, instance: row };
        }
      } catch {
        await markNeedsReconnect(db, instanceId, "Stored access token is unreadable.", now());
        throw new ConsoleError(409, "needs_reconnect", "This instance needs to be reconnected.");
      }
    }

    const leaseOwner = randomBase64Url(18);
    const nowMs = now();
    const leaseUntil = nowMs + leaseTtl;
    const claimed = await db
      .prepare(
        `UPDATE instance SET refresh_lease_until = ?, refresh_lease_owner = ?
         WHERE id = ? AND status IN ('ok', 'unreachable') AND refresh_token_enc IS NOT NULL
           AND (refresh_lease_until IS NULL OR refresh_lease_until < ?)`,
      )
      .bind(leaseUntil, leaseOwner, instanceId, nowMs)
      .run();
    if ((claimed.meta.changes ?? 0) === 1) {
      return refreshAsLeader(options, instanceId, leaseOwner, leaseUntil, stale);
    }

    if (now() >= deadline) {
      throw new ConsoleError(
        503,
        "refresh_busy",
        "Another request is refreshing this instance; try again.",
      );
    }
    await sleep(pollMs);
  }
}
