// POST /api/auth/stepup { instanceId?, next } — signed-in fresh passkey
// verification for a destructive action. Runs the instance authorize flow
// with `prompt=login&max_age=0`; the callback updates fresh_auth_at and
// returns to `next`.
import { defineHandler } from "void";

import {
  allowsLoopbackTargets,
  consoleOriginFor,
} from "../../../pages/_lib/server/console-origin.ts";
import { serializeOAuthNonceCookie, startStepup } from "../../../pages/_lib/server/connect.ts";
import { assertSameOriginCsrf } from "../../../pages/_lib/server/csrf.ts";
import { errorResponse } from "../../../pages/_lib/server/errors.ts";
import { dbFromContext, readJsonObject } from "../../../pages/_lib/server/runtime.ts";
import { requireConsoleSession } from "../../../pages/_lib/server/session.ts";

export const POST = defineHandler(async (c) => {
  try {
    const request = c.req.raw;
    const consoleOrigin = consoleOriginFor(request, c.env);
    assertSameOriginCsrf(request, consoleOrigin);
    const session = requireConsoleSession();
    const db = dbFromContext(c);
    const body = await readJsonObject(request);
    const instanceId =
      typeof body["instanceId"] === "string" && body["instanceId"].trim() !== ""
        ? body["instanceId"].trim()
        : null;
    const next = typeof body["next"] === "string" ? body["next"] : "/instances";
    const result = await startStepup(
      { db, allowLoopback: allowsLoopbackTargets(consoleOrigin, c.env) },
      {
        userId: session.user.id,
        consoleOrigin,
        instanceId,
        returnTo: next,
      },
    );
    return c.json({ authorizeUrl: result.authorizeUrl, expiresAt: result.expiresAt }, 200, {
      "set-cookie": serializeOAuthNonceCookie(consoleOrigin, result.nonce),
      "cache-control": "no-store",
    });
  } catch (error) {
    return errorResponse(error);
  }
});
