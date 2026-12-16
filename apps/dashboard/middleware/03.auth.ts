// Document-page auth gate plus the 30-day absolute session cap.
// The session cookie itself slides 7 days; this middleware ends any session
// older than 30 days regardless of activity (requireFreshAuth separately
// enforces a passkey assertion within the last five minutes for destructive
// actions).
import { defineMiddleware } from "void";
import { getSession } from "void/auth";

import { PROTECTED_PAGE_PATHS, PUBLIC_PAGE_PATHS } from "../pages/_lib/auth-paths.ts";
import { errorResponse } from "../pages/_lib/server/errors.ts";
import { requireFreshAuth, SESSION_ABSOLUTE_MAX_MS } from "../pages/_lib/server/session.ts";

/** Passkey management is gated by a passkey assertion within five minutes.
 * Bootstrap sign-up has no session, so it skips this and uses the setup token. */
const FRESH_AUTH_PATHS: Record<string, true> = {
  "/api/auth/passkey/delete-passkey": true,
  "/api/auth/passkey/generate-register-options": true,
  "/api/auth/passkey/verify-registration": true,
};

function sessionCookieName(secure: boolean): string {
  return `${secure ? "__Secure-" : ""}better-auth.session_token`;
}

function clearSessionCookie(secure: boolean): string {
  return `${sessionCookieName(secure)}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0${secure ? "; Secure" : ""}`;
}

export default defineMiddleware(async (c, next) => {
  const url = new URL(c.req.url);
  const path = url.pathname;
  const secure = url.protocol === "https:";
  const state = getSession();
  let capped = false;

  if (state !== null) {
    const createdAt = new Date(state.session.createdAt).getTime();
    if (!Number.isFinite(createdAt) || Date.now() - createdAt >= SESSION_ABSOLUTE_MAX_MS) {
      capped = true;
      const db = (c.env as Record<string, unknown>)["DB"] as D1Database | undefined;
      if (db) {
        await db
          .prepare("DELETE FROM session WHERE id = ? OR token = ?")
          .bind(state.session.id, state.session.token)
          .run()
          .catch(() => {});
      }
    }
  }

  const isProtectedPage =
    c.req.method === "GET" || c.req.method === "HEAD" ? PROTECTED_PAGE_PATHS[path] === true : false;
  const isAuthApi = path === "/api/auth" || path.startsWith("/api/auth/");
  const isApi = path === "/api" || path.startsWith("/api/");

  if (capped) {
    const clear = clearSessionCookie(secure);
    if (isProtectedPage) {
      return new Response(null, {
        status: 302,
        headers: {
          location: `/login?next=${encodeURIComponent(`${path}${url.search}`)}`,
          "set-cookie": clear,
          "cache-control": "no-store",
        },
      });
    }
    if (isApi && !isAuthApi) {
      return new Response(
        JSON.stringify({ code: "unauthenticated", message: "Sign in to the console first." }),
        {
          status: 401,
          headers: {
            "content-type": "application/json",
            "set-cookie": clear,
            "cache-control": "no-store",
          },
        },
      );
    }
    if (isAuthApi) {
      // Auth endpoints (including passkey sign-in) manage their own cookies;
      // the capped session row is already gone.
      await next();
      return;
    }
    if (PUBLIC_PAGE_PATHS[path] === true || path === "/oauth/callback") {
      // Public pages and the connect callback see a signed-out session;
      // expire the stale cookie on the way.
      await next();
      c.res.headers.append("Set-Cookie", clear);
      return;
    }
  }

  if (isProtectedPage && (state === null || capped)) {
    return new Response(null, {
      status: 302,
      headers: {
        location: `/login?next=${encodeURIComponent(`${path}${url.search}`)}`,
        "cache-control": "no-store",
      },
    });
  }

  if (state !== null && !capped && FRESH_AUTH_PATHS[path] === true) {
    try {
      requireFreshAuth();
    } catch (error) {
      return errorResponse(error);
    }
  }

  await next();
});
