// Document-page auth gate and console session resolution. The session cookie
// is resolved from D1 once per request and stored in the request local so
// route handlers and page loaders read it synchronously; expired or
// past-the-30-day-cap sessions are deleted.
import { defineMiddleware } from "void";

import { isProtectedPagePath, PUBLIC_PAGE_PATHS } from "../pages/_console/auth-paths.ts";
import type { ConsoleUser, InstanceSummary } from "../pages/_console/console.ts";
import {
  clearSessionCookie,
  loadConsoleSession,
  readSessionCookie,
  setConsoleSession,
  sessionCookie,
  type LoadedConsoleSession,
} from "../pages/_server/session.ts";
import { listInstances, toPublicInstance } from "../pages/_server/store.ts";

type SharedConsole = { user: ConsoleUser; instances: InstanceSummary[] } | null;

declare module "void" {
  interface CloudContextVariables {
    shared: {
      /** Signed-in console user and their instances, for the shell's first paint. */
      console: SharedConsole;
    };
  }
}

export default defineMiddleware(async (c, next) => {
  const url = new URL(c.req.url);
  const path = url.pathname;
  const isProtectedPage =
    c.req.method === "GET" || c.req.method === "HEAD" ? isProtectedPagePath(path) : false;
  const needsSession =
    isProtectedPage ||
    path === "/login" ||
    path === "/api" ||
    path.startsWith("/api/") ||
    path === "/oauth/callback";

  const token = readSessionCookie(c.req.raw);
  const env = (c.env ?? {}) as Record<string, unknown>;
  const db = env["DB"] as D1Database | undefined;
  let session: LoadedConsoleSession | null = null;
  if (needsSession && db !== undefined && db !== null) {
    if (token !== null) {
      session = await loadConsoleSession(db, token, Date.now());
      setConsoleSession(session?.info ?? null);
    } else {
      setConsoleSession(null);
    }
  }
  const refreshCookie = session?.refreshed === true && token !== null ? sessionCookie(token) : null;
  const withCookies = (response: Response, cookies: string[]): Response => {
    for (const cookie of cookies) {
      response.headers.append("Set-Cookie", cookie);
    }
    return response;
  };

  if (isProtectedPage && session === null) {
    const extra = token !== null ? [clearSessionCookie()] : [];
    return withCookies(
      new Response(null, {
        status: 302,
        headers: {
          location: `/login?next=${encodeURIComponent(`${path}${url.search}`)}`,
          "cache-control": "no-store",
        },
      }),
      extra,
    );
  }

  // Protected pages render the shell with the user and instance list on the
  // first paint; the client store seeds from it instead of fetching /api/me.
  let consoleShared: SharedConsole = null;
  if (isProtectedPage && session !== null && db !== undefined) {
    const rows = await listInstances(db, session.info.user.id);
    consoleShared = { user: session.info.user, instances: rows.map(toPublicInstance) };
    if (path === "/") {
      // The console home is the most recently used instance.
      const latest = [...rows].sort((a, b) => (b.last_used_at ?? 0) - (a.last_used_at ?? 0))[0];
      return withCookies(
        new Response(null, {
          status: 302,
          headers: {
            location: latest === undefined ? "/instances" : `/i/${encodeURIComponent(latest.id)}`,
            "cache-control": "no-store",
          },
        }),
        refreshCookie === null ? [] : [refreshCookie],
      );
    }
  }
  c.set("shared", { console: consoleShared });

  if (PUBLIC_PAGE_PATHS[path] === true && session !== null && path === "/login") {
    // Signed-in visitors never need the sign-in form.
    return withCookies(
      new Response(null, {
        status: 302,
        headers: { location: "/instances", "cache-control": "no-store" },
      }),
      refreshCookie === null ? [] : [refreshCookie],
    );
  }

  await next();
  if (session !== null) {
    c.res.headers.set("cache-control", "no-store");
  }
  if (refreshCookie !== null) {
    c.res.headers.append("Set-Cookie", refreshCookie);
  }
});
