// POST /api/console/open-registration { enabled } — console admin only: turn
// open registration on or off (off by default).
import { defineHandler } from "void";

import { setOpenRegistrationEnabled } from "../../../pages/_lib/server/accounts.ts";
import { consoleOriginFor } from "../../../pages/_lib/server/console-origin.ts";
import { assertSameOriginCsrf } from "../../../pages/_lib/server/csrf.ts";
import { ConsoleError, errorResponse } from "../../../pages/_lib/server/errors.ts";
import { dbFromContext, readJsonObject } from "../../../pages/_lib/server/runtime.ts";
import { requireConsoleAdmin } from "../../../pages/_lib/server/session.ts";

export const POST = defineHandler(async (c) => {
  try {
    assertSameOriginCsrf(c.req.raw, consoleOriginFor(c.req.raw, c.env));
    requireConsoleAdmin();
    const db = dbFromContext(c);
    const body = await readJsonObject(c.req.raw);
    if (typeof body["enabled"] !== "boolean") {
      throw new ConsoleError(400, "invalid_request", "enabled must be a boolean.");
    }
    const enabled = body["enabled"];
    await setOpenRegistrationEnabled(db, enabled);
    return c.json({ openRegistration: enabled }, 200, { "cache-control": "no-store" });
  } catch (error) {
    return errorResponse(error);
  }
});
