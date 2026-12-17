// DELETE /api/instances/:id — disconnect: require fresh passkey auth bound
// to the instance, revoke the refresh token at the runner (best effort), then
// delete the connection or, for the last instance, delete the console account
// and sign out.
// PATCH /api/instances/:id { displayName?, signinEnabled? } — rename an owned
// instance (console session only) and/or toggle whether it can sign in
// (requiring fresh auth from an already sign-in-enabled instance).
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
import {
  listInstances,
  toPublicInstance,
  updateInstanceDisplayName,
} from "../../../pages/_lib/server/store.ts";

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
    const hasDisplayName = Object.hasOwn(body, "displayName");
    const hasSigninEnabled = Object.hasOwn(body, "signinEnabled");
    if (!hasDisplayName && !hasSigninEnabled) {
      throw new ConsoleError(400, "invalid_request", "Provide displayName or signinEnabled.");
    }
    let displayName = "";
    if (hasDisplayName) {
      const rawDisplayName = body["displayName"];
      if (typeof rawDisplayName !== "string") {
        throw new ConsoleError(400, "invalid_request", "displayName must be a string.");
      }
      if (/[\u0000-\u001F\u007F]/.test(rawDisplayName)) {
        throw new ConsoleError(
          400,
          "invalid_request",
          "displayName contains invalid control characters.",
        );
      }
      displayName = rawDisplayName.trim();
      if (displayName.length < 1 || displayName.length > 80) {
        throw new ConsoleError(
          400,
          "invalid_request",
          "displayName must be between 1 and 80 characters.",
        );
      }
    }
    let enabled = false;
    if (hasSigninEnabled) {
      const rawEnabled = body["signinEnabled"];
      if (typeof rawEnabled !== "boolean") {
        throw new ConsoleError(400, "invalid_request", "signinEnabled must be true or false.");
      }
      enabled = rawEnabled;
    }
    if (hasSigninEnabled) {
      const owned = await listInstances(db, session.user.id);
      const enabledIds = owned.filter((row) => row.signin_enabled === 1).map((row) => row.id);
      requireFreshAuthAny(enabledIds);
      const updated = await setInstanceSignin(
        { db },
        { userId: session.user.id, instanceId, enabled },
      );
      if (!hasDisplayName) {
        return c.json({ instance: toPublicInstance(updated) }, 200, {
          "cache-control": "no-store",
        });
      }
    }
    const renamed = await updateInstanceDisplayName(
      db,
      instanceId,
      session.user.id,
      displayName,
      Date.now(),
    );
    if (renamed === null) {
      throw new ConsoleError(404, "instance_not_found", "Instance not found.");
    }
    return c.json({ instance: toPublicInstance(renamed) }, 200, {
      "cache-control": "no-store",
    });
  } catch (error) {
    return errorResponse(error);
  }
});
