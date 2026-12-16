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
import { isLoopbackOrigin } from "../../../pages/_lib/server/origins.ts";
import { allowSigninStart, signinClientKey } from "../../../pages/_lib/server/rate-limit.ts";
import { dbFromContext, readJsonObject } from "../../../pages/_lib/server/runtime.ts";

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
    const rateKey = signinClientKey(request, { loopback: isLoopbackOrigin(consoleOrigin) });
    if (rateKey === null) {
      console.warn("sign-in rate limit skipped: missing x-noite-client-ip");
    } else if (!allowSigninStart(rateKey)) {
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
