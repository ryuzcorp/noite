### Operator action required

- The temporary Farol `/v2/*` and `/v2/mcp` compatibility aliases are removed. `/v2/*` answers 404; use the canonical `/api/v1/*`, `/api/v1/mcp` and `/api/v1/openapi.json` endpoints instead, and update any scripts, bookmarks or API clients that still point at `/v2`.

### Removed

- Retired the `/v2` Farol compatibility mount, the `/v2/openapi.json` route, the `/v2/` OpenAPI path rewrite and the `/v2/preview-auth` alias. The committed OpenAPI snapshot lives at `apps/runner/openapi/v1.json`.
