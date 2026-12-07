import { defineMiddleware } from "void";

// Shell-only hardening: the dashboard never renders runner data server-side,
// but every shell response still carries framing and sniffing guards. Scoped
// narrowly on purpose: no `connect-src` (or any fetch/XHR) restriction — the
// browser talks to the operator's runner origin directly, and a CSP
// `connect-src` here would break pairing against it.
export default defineMiddleware(async (c, next) => {
  await next();
  c.res.headers.set("Content-Security-Policy", "frame-ancestors 'self'");
  c.res.headers.set("Referrer-Policy", "no-referrer");
  c.res.headers.set("X-Content-Type-Options", "nosniff");
});
