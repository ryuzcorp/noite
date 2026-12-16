// POST /api/instances/:id/reconnect — re-run the OAuth connect flow for an
// owned instance (fresh discovery, pending row, authorize URL + nonce cookie).
import { defineHandler } from "void";

import {
  allowsLoopbackTargets,
  consoleOriginFor,
} from "../../../../pages/_lib/server/console-origin.ts";
import { assertSameOriginCsrf } from "../../../../pages/_lib/server/csrf.ts";
import {
  serializeOAuthNonceCookie,
  startReconnect,
} from "../../../../pages/_lib/server/connect.ts";
import { errorResponse } from "../../../../pages/_lib/server/errors.ts";
import { dbFromContext } from "../../../../pages/_lib/server/runtime.ts";
import { requireConsoleSession } from "../../../../pages/_lib/server/session.ts";

export const POST = defineHandler(async (c) => {
  try {
    const consoleOrigin = consoleOriginFor(c.req.raw, c.env);
    assertSameOriginCsrf(c.req.raw, consoleOrigin);
    const session = requireConsoleSession();
    const db = dbFromContext(c);
    const instanceId = c.req.param("id") ?? "";
    const result = await startReconnect(
      { db, allowLoopback: allowsLoopbackTargets(consoleOrigin, c.env) },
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
