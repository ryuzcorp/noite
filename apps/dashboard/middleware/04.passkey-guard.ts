// Last-passkey guard: intercept POST /api/auth/passkey/delete-passkey after
// 03.auth's fresh-auth check and delete atomically only while the account
// keeps at least one passkey. Never calls next() for this path.
import { defineMiddleware } from "void";
import { ConsoleError, errorResponse } from "../pages/_lib/server/errors.ts";
import { requireFreshAuth } from "../pages/_lib/server/session.ts";

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", "cache-control": "no-store" },
  });
}

export default defineMiddleware(async (c, next) => {
  const path = new URL(c.req.raw.url).pathname;
  if (c.req.method !== "POST" || path !== "/api/auth/passkey/delete-passkey") {
    await next();
    return;
  }
  // requireFreshAuth enforces the 30-day cap and the 5-minute freshness even
  // when 03.auth let a capped /api/auth request through.
  let userId: string;
  try {
    userId = requireFreshAuth().user.id;
  } catch (error) {
    return errorResponse(error);
  }
  let body: unknown;
  try {
    body = await c.req.raw.json();
  } catch {
    return json(400, { code: "invalid_request", message: "Request body must be JSON." });
  }
  let id = "";
  if (typeof body === "object" && body !== null && !Array.isArray(body) && "id" in body) {
    id = typeof body.id === "string" ? body.id : "";
  }
  if (id === "") {
    return json(400, { code: "invalid_request", message: "Passkey id is required." });
  }
  const env = (c.env ?? {}) as Record<string, unknown>;
  const db = env["DB"] as D1Database | undefined;
  if (db === undefined || db === null) {
    return errorResponse(
      new ConsoleError(500, "database_unavailable", "Console database is unavailable."),
    );
  }
  const result = await db
    .prepare(
      `DELETE FROM passkey
       WHERE id = ?1 AND userId = ?2
         AND (SELECT COUNT(*) FROM passkey WHERE userId = ?2) > 1`,
    )
    .bind(id, userId)
    .run();
  if ((result.meta.changes ?? 0) !== 1) {
    return json(409, {
      code: "last_passkey",
      message: "Cannot delete the last passkey on this account.",
    });
  }
  return json(200, { status: true });
});
