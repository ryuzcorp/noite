// DELETE /api/instances/:id — disconnect: require fresh passkey auth,
// revoke the refresh token at the runner (best effort), then either clear the
// vaulted tokens or, for the last instance, delete the console account and
// sign out.
import { defineHandler } from "void";

import { consoleOriginFor } from "../../../pages/_lib/server/console-origin.ts";
import { assertSameOriginCsrf } from "../../../pages/_lib/server/csrf.ts";
import { disconnectInstance } from "../../../pages/_lib/server/connect.ts";
import { errorResponse } from "../../../pages/_lib/server/errors.ts";
import { dbFromContext, vaultKeyFromContext } from "../../../pages/_lib/server/runtime.ts";
import { clearSessionCookie, requireFreshAuth } from "../../../pages/_lib/server/session.ts";
import { toPublicInstance } from "../../../pages/_lib/server/store.ts";

export const DELETE = defineHandler(async (c) => {
  try {
    assertSameOriginCsrf(c.req.raw, consoleOriginFor(c.req.raw, c.env));
    const session = requireFreshAuth();
    const db = dbFromContext(c);
    const vaultKey = await vaultKeyFromContext(c);
    const instanceId = c.req.param("id") ?? "";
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
