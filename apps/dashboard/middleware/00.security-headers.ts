import { defineMiddleware } from "void";

// Response hardening: every console response carries framing and sniffing
// guards. Scoped narrowly on purpose: no `connect-src` (or any fetch/XHR)
// restriction — the browser talks same-origin to the console proxy, and the
// app's own assets and auth flow must keep working.
export default defineMiddleware(async (c, next) => {
  await next();
  if (!c.res.headers.has("Content-Security-Policy")) {
    c.res.headers.set("Content-Security-Policy", "frame-ancestors 'self'");
  }
  c.res.headers.set("Referrer-Policy", "no-referrer");
  c.res.headers.set("X-Content-Type-Options", "nosniff");
});
