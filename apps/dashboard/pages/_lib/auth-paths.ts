// Page access policy. Every document page is protected by default: an
// unauthenticated GET/HEAD redirects to /login. Only the pages listed in
// PUBLIC_PAGE_PATHS (and the OAuth connect callback) are reachable signed
// out. API routes and static assets handle their own access.

export const PUBLIC_PAGE_PATHS: Record<string, true> = {
  "/login": true,
  "/setup": true,
  "/signup": true,
};

/** Asset and tooling paths that are never document pages. */
function isAssetPath(path: string): boolean {
  if (path.startsWith("/@") || path.startsWith("/__") || path.startsWith("/node_modules/")) {
    return true;
  }
  if (path.startsWith("/assets/") || path === "/sw.js" || path.startsWith("/workbox-")) {
    return true;
  }
  const last = path.slice(path.lastIndexOf("/") + 1);
  return last.includes(".");
}

/** True when a GET/HEAD for `path` must carry a console session. */
export function isProtectedPagePath(path: string): boolean {
  if (path === "/api" || path.startsWith("/api/")) {
    return false;
  }
  if (path === "/oauth/callback" || PUBLIC_PAGE_PATHS[path] === true) {
    return false;
  }
  return !isAssetPath(path);
}
