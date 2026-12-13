### Changed

- Farol routes now mount canonically at `/api/v1{path}` (dropping the bare `/v1{path}` Farol duplicate) while keeping the temporary `/v2{path}` alias for one release. `/api/v1/openapi.json`, `/api/v1/mcp`, and `/api/v1/preview-auth` are now served (with `/v2/*` aliases retained). `apps/runner/openapi/v1.json` now emits canonical `/api/v1/*` paths.
