// GET /oauth/callback — finish an instance connect flow. Requires the same
// signed-in console user and the browser nonce cookie set when the flow
// started; exchanges the code server-side and redirects back into the app.
import { defineHandler } from "void";

import {
  clearOAuthNonceCookie,
  completeConnect,
  OAUTH_NONCE_COOKIE,
  readCookie,
} from "../../pages/_lib/server/connect.ts";
import { ConsoleError } from "../../pages/_lib/server/errors.ts";
import { isLoopbackOrigin } from "../../pages/_lib/server/origins.ts";
import { dbFromContext, vaultKeyFromContext } from "../../pages/_lib/server/runtime.ts";
import { currentConsoleSession } from "../../pages/_lib/server/session.ts";
import { getPending } from "../../pages/_lib/server/store.ts";

function redirect(location: string, cookie: string): Response {
  return new Response(null, {
    status: 302,
    headers: {
      location,
      "set-cookie": cookie,
      "cache-control": "no-store",
    },
  });
}

export const GET = defineHandler(async (c) => {
  const request = c.req.raw;
  const url = new URL(request.url);
  const consoleOrigin = url.origin;
  const clearCookie = clearOAuthNonceCookie(consoleOrigin);
  const session = currentConsoleSession();
  if (session === null) {
    return redirect(`/login?next=${encodeURIComponent("/instances")}`, clearCookie);
  }
  const state = url.searchParams.get("state") ?? "";
  let retrySuffix = "";
  let db: D1Database | null = null;
  try {
    db = dbFromContext(c);
  } catch {
    db = null;
  }
  if (db !== null && state !== "") {
    const pending = await getPending(db, state).catch(() => null);
    if (pending !== null && pending.owner_user_id === session.user.id) {
      retrySuffix = pending.instance_id
        ? `&retry_instance=${encodeURIComponent(pending.instance_id)}`
        : `&retry_url=${encodeURIComponent(pending.api_origin)}&retry_name=${encodeURIComponent(pending.display_name)}`;
    }
  }
  try {
    const vaultKey = await vaultKeyFromContext(c);
    await completeConnect(
      {
        db: dbFromContext(c),
        vaultKey,
        allowLoopback: isLoopbackOrigin(consoleOrigin),
      },
      {
        userId: session.user.id,
        consoleOrigin,
        query: url.searchParams,
        nonceCookie: readCookie(request.headers.get("cookie"), OAUTH_NONCE_COOKIE),
      },
    );
    return redirect("/instances?connected=1", clearCookie);
  } catch (error) {
    if (error instanceof ConsoleError) {
      return redirect(
        `/instances?connect_error=${encodeURIComponent(error.code)}&connect_message=${encodeURIComponent(error.message)}${retrySuffix}`,
        clearCookie,
      );
    }
    return redirect(
      `/instances?connect_error=connect_failed&connect_message=${encodeURIComponent("Connection failed.")}${retrySuffix}`,
      clearCookie,
    );
  }
});
