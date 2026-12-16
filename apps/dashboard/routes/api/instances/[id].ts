// DELETE /api/instances/:id — disconnect: require fresh passkey auth,
// revoke the refresh token at the runner (best effort), delete the vaulted
// tokens, and mark the instance needs_reconnect.
import { defineHandler } from "void";

import { consoleOriginFor } from "../../../pages/_lib/server/console-origin.ts";
import { assertSameOriginCsrf } from "../../../pages/_lib/server/csrf.ts";
import { disconnectInstance } from "../../../pages/_lib/server/connect.ts";
import { errorResponse } from "../../../pages/_lib/server/errors.ts";
import { dbFromContext, vaultKeyFromContext } from "../../../pages/_lib/server/runtime.ts";
import { requireFreshAuth } from "../../../pages/_lib/server/session.ts";
import { toPublicInstance } from "../../../pages/_lib/server/store.ts";

export const DELETE = defineHandler(async (c) => {
  try {
    assertSameOriginCsrf(c.req.raw, consoleOriginFor(c.req.raw, c.env));
    const session = requireFreshAuth();
    const db = dbFromContext(c);
    const vaultKey = await vaultKeyFromContext(c);
    const instanceId = c.req.param("id") ?? "";
    const row = await disconnectInstance(
      { db, vaultKey, allowLoopback: false },
      { userId: session.user.id, instanceId },
    );
    return c.json({ instance: toPublicInstance(row) }, 200, { "cache-control": "no-store" });
  } catch (error) {
    return errorResponse(error);
  }
});
