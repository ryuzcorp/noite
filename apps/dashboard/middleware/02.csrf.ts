// CSRF guard for every state-changing console API request, including the
// proxied runner calls and sign-in/step-up starts: require an exact Origin
// match with the console origin plus the x-noite-console custom header.
import { defineMiddleware } from "void";

import { consoleOriginFor } from "../pages/_lib/server/console-origin.ts";
import { assertSameOriginCsrf, isStateChangingMethod } from "../pages/_lib/server/csrf.ts";
import { ConsoleError, errorResponse } from "../pages/_lib/server/errors.ts";

export default defineMiddleware(async (c, next) => {
  const path = new URL(c.req.url).pathname;
  if (path.startsWith("/api/") && isStateChangingMethod(c.req.method)) {
    try {
      assertSameOriginCsrf(c.req.raw, consoleOriginFor(c.req.raw, c.env));
    } catch (error) {
      if (error instanceof ConsoleError) {
        return new Response(JSON.stringify({ code: error.code, message: error.message }), {
          status: error.status,
          headers: { "content-type": "application/json", "cache-control": "no-store" },
        });
      }
      return errorResponse(error);
    }
  }
  await next();
});
