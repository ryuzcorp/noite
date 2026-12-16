// POST /api/auth/signin { instanceUrl, next? } — signed-out entry into the
// instance OAuth flow. Discovery is pinned to the instance origin, with an
// api.<host> retry for bare instance hostnames; the pending row starts in
// `signin` mode with no console session.
import { defineHandler } from "void";

import {
  allowsLoopbackTargets,
  consoleOriginFor,
} from "../../../pages/_lib/server/console-origin.ts";
import { serializeOAuthNonceCookie, startSignin } from "../../../pages/_lib/server/connect.ts";
import { assertSameOriginCsrf } from "../../../pages/_lib/server/csrf.ts";
import { ConsoleError, errorResponse } from "../../../pages/_lib/server/errors.ts";
import { allowSigninStart } from "../../../pages/_lib/server/rate-limit.ts";
import { dbFromContext, readJsonObject } from "../../../pages/_lib/server/runtime.ts";

function clientIp(request: Request): string {
  const cf = request.headers.get("cf-connecting-ip");
  if (cf !== null && cf.trim() !== "") {
    return cf.trim();
  }
  const forwarded = request.headers.get("x-forwarded-for");
  if (forwarded !== null && forwarded.trim() !== "") {
    return forwarded.split(",")[0]?.trim() ?? "unknown";
  }
  return "local";
}

export const POST = defineHandler(async (c) => {
  try {
    const request = c.req.raw;
    const consoleOrigin = consoleOriginFor(request, c.env);
    assertSameOriginCsrf(request, consoleOrigin);
    const db = dbFromContext(c);
    const body = await readJsonObject(request);
    const rawUrl = typeof body["instanceUrl"] === "string" ? body["instanceUrl"] : "";
    if (rawUrl.trim() === "") {
      throw new ConsoleError(400, "invalid_instance_url", "Enter an instance URL.");
    }
    if (!allowSigninStart(clientIp(request))) {
      throw new ConsoleError(429, "rate_limited", "Too many sign-in attempts. Try again later.");
    }
    const next = typeof body["next"] === "string" ? body["next"] : null;
    const result = await startSignin(
      { db, allowLoopback: allowsLoopbackTargets(consoleOrigin, c.env) },
      { consoleOrigin, rawUrl, returnTo: next },
    );
    return c.json({ authorizeUrl: result.authorizeUrl, expiresAt: result.expiresAt }, 200, {
      "set-cookie": serializeOAuthNonceCookie(consoleOrigin, result.nonce),
      "cache-control": "no-store",
    });
  } catch (error) {
    return errorResponse(error);
  }
});
