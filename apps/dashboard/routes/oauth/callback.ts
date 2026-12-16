// GET /oauth/callback — finish an instance sign-in/connect/reconnect/step-up
// flow. The pending row plus the browser nonce cookie bind the callback;
// connect, reconnect and step-up also require the signed-in console session
// recorded on the pending row.
import { defineHandler } from "void";

import {
  clearOAuthNonceCookie,
  completeConnect,
  oauthNonceCookieName,
  readCookie,
} from "../../pages/_lib/server/connect.ts";
import { allowsLoopbackTargets, consoleOriginFor } from "../../pages/_lib/server/console-origin.ts";
import { ConsoleError } from "../../pages/_lib/server/errors.ts";
import { dbFromContext, vaultKeyFromContext } from "../../pages/_lib/server/runtime.ts";
import { currentConsoleSession, sessionCookie } from "../../pages/_lib/server/session.ts";
import { getPending, type PendingRow } from "../../pages/_lib/server/store.ts";

function redirect(location: string, cookies: string[]): Response {
  const headers = new Headers({
    location,
    "cache-control": "no-store",
  });
  for (const cookie of cookies) {
    headers.append("set-cookie", cookie);
  }
  return new Response(null, { status: 302, headers });
}

export const GET = defineHandler(async (c) => {
  const request = c.req.raw;
  const url = new URL(request.url);
  const consoleOrigin = consoleOriginFor(request, c.env);
  const clearCookie = clearOAuthNonceCookie(consoleOrigin);
  const session = currentConsoleSession();
  const state = url.searchParams.get("state") ?? "";
  let db: D1Database | null = null;
  try {
    db = dbFromContext(c);
  } catch {
    db = null;
  }
  let pending: PendingRow | null = null;
  if (db !== null && state !== "") {
    pending = await getPending(db, state).catch(() => null);
  }
  if (pending !== null && pending.mode !== "signin" && session === null) {
    return redirect(`/login?next=${encodeURIComponent("/instances")}`, [clearCookie]);
  }
  const retrySuffix =
    pending !== null &&
    (pending.mode === "reconnect" || pending.mode === "connect") &&
    pending.instance_id !== null
      ? `&retry_instance=${encodeURIComponent(pending.instance_id)}`
      : "";
  try {
    const vaultKey = await vaultKeyFromContext(c);
    const result = await completeConnect(
      {
        db: dbFromContext(c),
        vaultKey,
        allowLoopback: allowsLoopbackTargets(consoleOrigin, c.env),
      },
      {
        userId: session?.user.id ?? null,
        sessionId: session?.session.id ?? null,
        consoleOrigin,
        query: url.searchParams,
        nonceCookie: readCookie(request.headers.get("cookie"), oauthNonceCookieName(consoleOrigin)),
      },
    );
    if (result.mode === "signin") {
      const cookies = [clearCookie];
      if (result.session !== null) {
        cookies.unshift(sessionCookie(result.session.token));
      }
      return redirect(result.returnTo ?? "/instances", cookies);
    }
    if (result.mode === "stepup") {
      return redirect(result.returnTo ?? "/instances", [clearCookie]);
    }
    return redirect(`/instances?connected=1`, [clearCookie]);
  } catch (error) {
    const code = error instanceof ConsoleError ? error.code : "connect_failed";
    if (pending?.mode === "signin") {
      return redirect(`/login?connect_error=${encodeURIComponent(code)}`, [clearCookie]);
    }
    return redirect(`/instances?connect_error=${encodeURIComponent(code)}${retrySuffix}`, [
      clearCookie,
    ]);
  }
});
