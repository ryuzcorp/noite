// GET /api/console/accounts — console admin only: current console accounts
// with roles, pending invitations, and the open-registration flag.
import { defineHandler } from "void";

import { listConsoleAccounts } from "../../../pages/_lib/server/accounts.ts";
import { errorResponse } from "../../../pages/_lib/server/errors.ts";
import { dbFromContext } from "../../../pages/_lib/server/runtime.ts";
import { requireConsoleAdmin } from "../../../pages/_lib/server/session.ts";

export const GET = defineHandler(async (c) => {
  try {
    requireConsoleAdmin();
    const db = dbFromContext(c);
    const overview = await listConsoleAccounts(db);
    return c.json(overview, 200, { "cache-control": "no-store" });
  } catch (error) {
    return errorResponse(error);
  }
});
