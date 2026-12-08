// The dashboard's Client ID Metadata Document (OAuth CIMD): served at
// `/oauth/client.json` so any https dashboard — this one or a custom origin
// — identifies to the runner by its own document URL. The runner fetches it
// (https only, SSRF-guarded) and honors `redirect_uris` + `client_name`.
// Loopback dashboards never use this document: they send the runner's
// pre-known `http://localhost` dev id instead (see `clientIdFor`).
//
// The document is built from the request Host, so custom origins self-host
// with no code change: deploy this dashboard anywhere https and its client
// id is `<that-origin>/oauth/client.json` with the matching redirect.

import { defineMiddleware } from "void";

import brand from "../brand.json";
import { SCOPES } from "../pages/_lib/scopes.ts";

export default defineMiddleware(async (c, next) => {
  const url = new URL(c.req.url);
  if (url.pathname !== "/oauth/client.json") {
    await next();
    return;
  }
  if (c.req.method !== "GET" && c.req.method !== "HEAD") {
    return c.json({ error: "method_not_allowed" }, 405);
  }
  const origin = url.origin;
  return c.json(
    {
      client_id: `${origin}/oauth/client.json`,
      client_name: brand.name,
      redirect_uris: [`${origin}/oauth/callback`],
      grant_types: ["authorization_code"],
      response_types: ["code"],
      token_endpoint_auth_method: "none",
      scope: SCOPES.map((option) => option.scope).join(" "),
    },
    200,
    { "cache-control": "no-store" },
  );
});
