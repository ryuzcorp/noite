// Protected app pages: unauthenticated document requests redirect to /login.
// Keep this list in sync with pages/*.tsx app routes (API routes and public
// pages handle their own access).
export const PROTECTED_PAGE_PATHS: Record<string, true> = {
  "/": true,
  "/account": true,
  "/ci": true,
  "/data": true,
  "/deploy": true,
  "/deployments": true,
  "/env": true,
  "/errors": true,
  "/instances": true,
  "/invites": true,
  "/metrics": true,
  "/project-settings": true,
  "/projects": true,
  "/replay": true,
  "/settings": true,
};

export const PUBLIC_PAGE_PATHS: Record<string, true> = {
  "/login": true,
  "/setup": true,
};
