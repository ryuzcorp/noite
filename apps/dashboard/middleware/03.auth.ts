// Document-page auth gate plus the 30-day absolute session cap.
// The session cookie itself slides 7 days; this middleware ends any session
// older than 30 days regardless of activity (requireFreshAuth separately
// enforces a passkey assertion within the last five minutes for destructive
// actions).
import { defineMiddleware } from "void";
import { getSession } from "void/auth";

import { isProtectedPagePath, PUBLIC_PAGE_PATHS } from "../pages/_lib/auth-paths.ts";
import type { ConsoleUser, InstanceSummary } from "../pages/_lib/console.ts";
import { errorResponse } from "../pages/_lib/server/errors.ts";
import {
  currentConsoleSession,
  requireFreshAuth,
  SESSION_ABSOLUTE_MAX_MS,
} from "../pages/_lib/server/session.ts";
import { listInstances, toPublicInstance } from "../pages/_lib/server/store.ts";

type SharedConsole = { user: ConsoleUser; instances: InstanceSummary[] } | null;

declare module "void" {
  interface CloudContextVariables {
    shared: {
      /** Signed-in console user and their instances, for the shell's first paint. */
      console: SharedConsole;
    };
  }
}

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
    c.req.method === "GET" || c.req.method === "HEAD" ? isProtectedPagePath(path) : false;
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

  // Protected pages render the shell with the user and instance list on the
  // first paint; the client store seeds from it instead of fetching /api/me.
  let consoleShared: SharedConsole = null;
  if (isProtectedPage) {
    const session = currentConsoleSession();
    const db = (c.env as Record<string, unknown>)["DB"] as D1Database | undefined;
    if (session !== null && db !== undefined) {
      const rows = await listInstances(db, session.user.id);
      consoleShared = { user: session.user, instances: rows.map(toPublicInstance) };
      if (path === "/") {
        // The console home is the most recently used instance.
        const latest = [...rows].sort((a, b) => (b.last_used_at ?? 0) - (a.last_used_at ?? 0))[0];
        return new Response(null, {
          status: 302,
          headers: {
            location: latest === undefined ? "/instances" : `/i/${encodeURIComponent(latest.id)}`,
            "cache-control": "no-store",
          },
        });
      }
    }
  }
  c.set("shared", { console: consoleShared });

  await next();
});
