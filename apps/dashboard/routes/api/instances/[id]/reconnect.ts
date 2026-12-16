// POST /api/instances/:id/reconnect — re-run the OAuth connect flow for an
// owned instance (fresh discovery, pending row, authorize URL + nonce cookie).
import { defineHandler } from "void";

import { assertSameOriginCsrf } from "../../../../pages/_lib/server/csrf.ts";
import {
  serializeOAuthNonceCookie,
  startReconnect,
} from "../../../../pages/_lib/server/connect.ts";
import { errorResponse } from "../../../../pages/_lib/server/errors.ts";
import { isLoopbackOrigin } from "../../../../pages/_lib/server/origins.ts";
import { dbFromContext, requestOrigin } from "../../../../pages/_lib/server/runtime.ts";
import { requireConsoleSession } from "../../../../pages/_lib/server/session.ts";

export const POST = defineHandler(async (c) => {
  try {
    assertSameOriginCsrf(c.req.raw);
    const session = requireConsoleSession();
    const db = dbFromContext(c);
    const consoleOrigin = requestOrigin(c.req.raw);
    const instanceId = c.req.param("id") ?? "";
    const result = await startReconnect(
      { db, allowLoopback: isLoopbackOrigin(consoleOrigin) },
      { userId: session.user.id, consoleOrigin, instanceId },
    );
    return c.json({ authorizeUrl: result.authorizeUrl, expiresAt: result.expiresAt }, 200, {
      "set-cookie": serializeOAuthNonceCookie(consoleOrigin, result.nonce),
      "cache-control": "no-store",
    });
  } catch (error) {
    return errorResponse(error);
  }
});
