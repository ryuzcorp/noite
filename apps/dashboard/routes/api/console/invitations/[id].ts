// DELETE /api/console/invitations/:id — console admin only: revoke a pending
// invitation.
import { defineHandler } from "void";

import { revokeInvitation } from "../../../../pages/_lib/server/accounts.ts";
import { consoleOriginFor } from "../../../../pages/_lib/server/console-origin.ts";
import { assertSameOriginCsrf } from "../../../../pages/_lib/server/csrf.ts";
import { ConsoleError, errorResponse } from "../../../../pages/_lib/server/errors.ts";
import { dbFromContext } from "../../../../pages/_lib/server/runtime.ts";
import { requireConsoleAdmin } from "../../../../pages/_lib/server/session.ts";

export const DELETE = defineHandler(async (c) => {
  try {
    assertSameOriginCsrf(c.req.raw, consoleOriginFor(c.req.raw, c.env));
    requireConsoleAdmin();
    const db = dbFromContext(c);
    const id = c.req.param("id") ?? "";
    const revoked = await revokeInvitation(db, id);
    if (!revoked) {
      throw new ConsoleError(404, "invitation_not_found", "Invitation not found.");
    }
    return c.json({ revoked: true }, 200, { "cache-control": "no-store" });
  } catch (error) {
    return errorResponse(error);
  }
});
