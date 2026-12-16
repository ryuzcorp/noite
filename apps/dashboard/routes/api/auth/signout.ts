// POST /api/auth/signout — delete the current console session row and clear
// the session cookie.
import { defineHandler } from "void";

import { consoleOriginFor } from "../../../pages/_lib/server/console-origin.ts";
import { assertSameOriginCsrf } from "../../../pages/_lib/server/csrf.ts";
import { errorResponse } from "../../../pages/_lib/server/errors.ts";
import { dbFromContext } from "../../../pages/_lib/server/runtime.ts";
import {
  clearSessionCookie,
  deleteSessionByToken,
  readSessionCookie,
} from "../../../pages/_lib/server/session.ts";

export const POST = defineHandler(async (c) => {
  try {
    const request = c.req.raw;
    assertSameOriginCsrf(request, consoleOriginFor(request, c.env));
    const db = dbFromContext(c);
    const token = readSessionCookie(request);
    if (token !== null) {
      await deleteSessionByToken(db, token);
    }
    return c.json({ ok: true }, 200, {
      "set-cookie": clearSessionCookie(),
      "cache-control": "no-store",
    });
  } catch (error) {
    return errorResponse(error);
  }
});
