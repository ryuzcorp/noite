import { theme, themeStyle } from "coatx/themes.stylex";
import { defineMiddleware } from "void";

import { appBrand, initials, onAccent } from "../pages/_shell/brand.ts";

// Unknown URLs land here: Void's pages fallback answers 404, and this
// middleware swaps the default body for a branded page. A middleware —
// not a `[...path]` catch-all page — because the catch-all would also
// claim the dev component sources (`/pages/*.tsx`) and break hydration.
// Only document navigations are rewritten (last segment without a dot,
// accepting HTML): API calls, assets, and the page-JSON protocol keep
// Void's default answers byte-identical.
function escapeHtml(text: string): string {
  return text.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

// The scope classes are deterministic per coatx version: compute once.
const lightScope = theme("light");
const brandVars = themeStyle({ colors: { primary: appBrand.accent, ring: appBrand.accent } }) ?? "";

// A self-contained light-theme page: no app stylesheets are linked (their
// hashed names are unknown here), so the surface, radius, and type echo the
// coatx light theme inline and the brand accent drives the mark + button.
function notFoundDocument(): string {
  const fg = onAccent(appBrand.accent);
  const mark = initials(appBrand.name);
  const name = escapeHtml(appBrand.name);
  const accent = escapeHtml(appBrand.accent);
  return `<!doctype html>
<html lang="en" class="${lightScope}" style="${brandVars}">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<meta name="theme-color" content="${accent}" />
<link rel="icon" href="/favicon.svg" type="image/svg+xml" />
<title>Not found | ${name}</title>
</head>
<body style="margin:0;font-family:ui-sans-serif,system-ui,-apple-system,sans-serif;background:#ffffff;color:#09090b">
<header style="background:#ffffff;border-bottom:1px solid #e4e4e7;padding:12px 16px;display:flex;align-items:center;gap:8px;font-size:18px;font-weight:600">
<span aria-hidden="true" style="display:inline-flex;width:36px;height:36px;align-items:center;justify-content:center;border-radius:8px;font-size:16px;font-weight:700;background:${accent};color:${fg}">${escapeHtml(mark)}</span>${name}</header>
<main style="max-width:512px;margin:0 auto;padding:48px 16px 112px">
<div style="background:#ffffff;border:1px solid #e4e4e7;border-radius:12px;box-shadow:0 1px 2px rgba(0,0,0,.05);padding:56px 24px;text-align:center">
<h1 style="margin:0 0 8px;font-size:24px;letter-spacing:-0.01em">Page not found</h1>
<p style="margin:0 0 24px;color:#52525b">The link may be old, or the page may have moved.</p>
<a href="/" style="display:inline-block;height:40px;line-height:40px;padding:0 24px;border-radius:8px;text-decoration:none;font-weight:600;font-size:14px;background:${accent};color:${fg}">Back home</a>
</div>
</main>
</body>
</html>
`;
}

export default defineMiddleware(async (c, next) => {
  await next();
  if (c.res.status !== 404) {
    return;
  }
  if (!(c.req.header("accept") ?? "").includes("text/html")) {
    return;
  }
  const path = new URL(c.req.url).pathname;
  if (
    path.startsWith("/assets/") ||
    path.startsWith("/@id/") ||
    path.startsWith("/__void") ||
    path.startsWith("/__debug")
  ) {
    return;
  }
  if (path.slice(path.lastIndexOf("/") + 1).includes(".")) {
    return;
  }
  c.res = new Response(notFoundDocument(), {
    status: 404,
    headers: { "content-type": "text/html; charset=utf-8" },
  });
});
