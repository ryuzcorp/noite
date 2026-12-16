// DELETE /api/instances/:id — disconnect: require fresh passkey auth bound
// to the instance, revoke the refresh token at the runner (best effort), then
// delete the connection or, for the last instance, delete the console account
// and sign out.
// PATCH /api/instances/:id { signinEnabled } — toggle whether the instance
// can sign in, requiring fresh auth from an already sign-in-enabled instance.
import { defineHandler } from "void";

import { consoleOriginFor } from "../../../pages/_lib/server/console-origin.ts";
import { assertSameOriginCsrf } from "../../../pages/_lib/server/csrf.ts";
import { disconnectInstance, setInstanceSignin } from "../../../pages/_lib/server/connect.ts";
import { ConsoleError, errorResponse } from "../../../pages/_lib/server/errors.ts";
import {
  dbFromContext,
  readJsonObject,
  vaultKeyFromContext,
} from "../../../pages/_lib/server/runtime.ts";
import {
  clearSessionCookie,
  requireConsoleSession,
  requireFreshAuth,
  requireFreshAuthAny,
} from "../../../pages/_lib/server/session.ts";
import { listInstances, toPublicInstance } from "../../../pages/_lib/server/store.ts";

export const DELETE = defineHandler(async (c) => {
  try {
    assertSameOriginCsrf(c.req.raw, consoleOriginFor(c.req.raw, c.env));
    const instanceId = c.req.param("id") ?? "";
    const session = requireFreshAuth(instanceId);
    const db = dbFromContext(c);
    const vaultKey = await vaultKeyFromContext(c);
    const result = await disconnectInstance(
      { db, vaultKey, allowLoopback: false },
      { userId: session.user.id, instanceId },
    );
    if (result.signedOut) {
      return c.json({ signedOut: true }, 200, {
        "set-cookie": clearSessionCookie(),
        "cache-control": "no-store",
      });
    }
    return c.json(
      {
        instance: result.instance === null ? null : toPublicInstance(result.instance),
        signedOut: false,
      },
      200,
      { "cache-control": "no-store" },
    );
  } catch (error) {
    return errorResponse(error);
  }
});

export const PATCH = defineHandler(async (c) => {
  try {
    const request = c.req.raw;
    assertSameOriginCsrf(request, consoleOriginFor(request, c.env));
    const session = requireConsoleSession();
    const db = dbFromContext(c);
    const instanceId = c.req.param("id") ?? "";
    const body = await readJsonObject(request);
    const enabled = body["signinEnabled"];
    if (typeof enabled !== "boolean") {
      throw new ConsoleError(400, "invalid_request", "signinEnabled must be true or false.");
    }
    const owned = await listInstances(db, session.user.id);
    const enabledIds = owned.filter((row) => row.signin_enabled === 1).map((row) => row.id);
    requireFreshAuthAny(enabledIds);
    const updated = await setInstanceSignin(
      { db },
      { userId: session.user.id, instanceId, enabled },
    );
    return c.json({ instance: toPublicInstance(updated) }, 200, {
      "cache-control": "no-store",
    });
  } catch (error) {
    return errorResponse(error);
  }
});
