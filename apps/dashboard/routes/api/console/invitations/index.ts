// POST /api/console/invitations { email, role } — console admin only: create a
// one-time invitation and return its /signup?invite=<token> link.
import { defineHandler } from "void";

import { createInvitation } from "../../../../pages/_lib/server/accounts.ts";
import { consoleOriginFor } from "../../../../pages/_lib/server/console-origin.ts";
import { assertSameOriginCsrf } from "../../../../pages/_lib/server/csrf.ts";
import { errorResponse } from "../../../../pages/_lib/server/errors.ts";
import { dbFromContext, readJsonObject } from "../../../../pages/_lib/server/runtime.ts";
import { requireConsoleAdmin } from "../../../../pages/_lib/server/session.ts";

export const POST = defineHandler(async (c) => {
  try {
    assertSameOriginCsrf(c.req.raw, consoleOriginFor(c.req.raw, c.env));
    const session = requireConsoleAdmin();
    const db = dbFromContext(c);
    const body = await readJsonObject(c.req.raw);
    const created = await createInvitation(db, {
      email: body["email"],
      role: body["role"],
      invitedByUserId: session.user.id,
    });
    const invitePath = `/signup?invite=${encodeURIComponent(created.token)}`;
    return c.json({ invitation: created.invitation, inviteUrl: invitePath }, 201, {
      "cache-control": "no-store",
    });
  } catch (error) {
    return errorResponse(error);
  }
});
