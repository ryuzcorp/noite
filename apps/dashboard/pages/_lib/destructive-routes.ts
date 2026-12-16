// Destructive runner routes that require a fresh passkey assertion on the
// console proxy. Shared by the server check and the browser step-up helper so
// both sides agree on the route list.

export interface FreshAuthRoute {
  method: "DELETE" | "POST";
  pattern: string;
}

/** Patterns are relative to the runner's `/api/v1` base and use `:id` for one
 * path segment. */
export const FRESH_AUTH_ROUTES: readonly FreshAuthRoute[] = [
  { method: "DELETE", pattern: "/projects/:id" },
  { method: "DELETE", pattern: "/members/:id" },
  { method: "POST", pattern: "/projects/:id/tokens" },
  { method: "DELETE", pattern: "/oidc-trust/:id" },
  { method: "POST", pattern: "/invites" },
  { method: "DELETE", pattern: "/invites/:id" },
  { method: "POST", pattern: "/grants" },
  { method: "POST", pattern: "/pairing/token" },
  { method: "POST", pattern: "/projects/:id/transfer/import" },
  {
    method: "POST",
    pattern: "/projects/:id/data/d1/:id/snapshots/:id/restore",
  },
];

function decodeSegments(path: string): string[] | null {
  let clean = path.split("?")[0] ?? "";
  if (clean === "/api/v1") {
    clean = "";
  } else if (clean.startsWith("/api/v1/")) {
    clean = clean.slice("/api/v1".length);
  }
  clean = clean.replace(/^\/+/u, "").replace(/\/+$/u, "");
  if (clean === "") {
    return [];
  }
  const segments: string[] = [];
  for (const raw of clean.split("/")) {
    try {
      segments.push(decodeURIComponent(raw));
    } catch {
      return null;
    }
  }
  return segments;
}

function matchesPattern(segments: readonly string[], pattern: string): boolean {
  const expected = pattern.split("/").filter((part) => part !== "");
  if (segments.length !== expected.length) {
    return false;
  }
  for (let index = 0; index < expected.length; index++) {
    const part = expected[index] ?? "";
    const actual = segments[index] ?? "";
    if (part.startsWith(":")) {
      if (actual === "") {
        return false;
      }
    } else if (part !== actual) {
      return false;
    }
  }
  return true;
}

/** True when the proxied method + path is one of the destructive routes. */
export function isFreshAuthRequired(method: string, path: string): boolean {
  const upper = method.toUpperCase();
  const segments = decodeSegments(path);
  if (segments === null) {
    return false;
  }
  return FRESH_AUTH_ROUTES.some(
    (route) => route.method === upper && matchesPattern(segments, route.pattern),
  );
}
