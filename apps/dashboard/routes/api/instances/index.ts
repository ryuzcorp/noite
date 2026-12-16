// GET /api/instances — list owned instances.
// POST /api/instances { url, name? } — validate origin, discover the runner,
// create a pending connect row + browser nonce cookie, return authorize URL.
import { defineHandler } from "void";

import {
  allowsLoopbackTargets,
  consoleOriginFor,
} from "../../../pages/_lib/server/console-origin.ts";
import { assertSameOriginCsrf } from "../../../pages/_lib/server/csrf.ts";
import { serializeOAuthNonceCookie, startConnect } from "../../../pages/_lib/server/connect.ts";
import { ConsoleError, errorResponse } from "../../../pages/_lib/server/errors.ts";
import { dbFromContext, readJsonObject } from "../../../pages/_lib/server/runtime.ts";
import { requireConsoleSession } from "../../../pages/_lib/server/session.ts";
import { listInstances, toPublicInstance } from "../../../pages/_lib/server/store.ts";

export const GET = defineHandler(async (c) => {
  try {
    const session = requireConsoleSession();
    const db = dbFromContext(c);
    const rows = await listInstances(db, session.user.id);
    return c.json({ instances: rows.map(toPublicInstance) }, 200, {
      "cache-control": "no-store",
    });
  } catch (error) {
    return errorResponse(error);
  }
});

export const POST = defineHandler(async (c) => {
  try {
    const consoleOrigin = consoleOriginFor(c.req.raw, c.env);
    assertSameOriginCsrf(c.req.raw, consoleOrigin);
    const session = requireConsoleSession();
    const db = dbFromContext(c);
    const body = await readJsonObject(c.req.raw);
    const rawUrl = typeof body["url"] === "string" ? body["url"] : "";
    if (rawUrl.trim() === "") {
      throw new ConsoleError(400, "invalid_instance_url", "Enter an instance URL.");
    }
    const displayName = typeof body["name"] === "string" ? body["name"] : undefined;
    const result = await startConnect(
      { db, allowLoopback: allowsLoopbackTargets(consoleOrigin, c.env) },
      {
        userId: session.user.id,
        consoleOrigin,
        rawUrl,
        displayName,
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
