# Noite Dashboard

Thin browser client for a Noite Farol runner (`app.noite.now` M1). The Void
server only serves the shell and static assets — **no loader or action ever
calls the runner**. Every runner call is a browser `fetch` straight to the
runner's `/v2` API with the pairing grant in the `Authorization` header.

- Pairing: OAuth 2.0 + S256 PKCE. The operator approves the challenge over
  the runner admin socket (`noite-runner admin approve create …`), the
  browser exchanges the one-use `ap_…` code via `POST /v2/pairing/token`,
  unpairing revokes via `POST /v2/pairing/revoke`.
- The grant lives in memory only (`pages/_lib/session.ts`) — never
  `localStorage`, `sessionStorage`, cookies, or URLs. Reload = re-pair.
- Types in `pages/_lib/v2.ts` are hand-maintained and pinned to the
  committed OpenAPI snapshot (`apps/runner/openapi/v2.json`, compared — never rewritten — by the runner's `openapi_snapshot` test) by `pages/_lib/v2.test.ts`. After a
  runner change: `UPDATE_OPENAPI=1 cargo test --locked openapi_snapshot` in
  `apps/runner`, then update `v2.ts` to match.
- Lifecycles (pairing, deploy request, stream connection) are closed
  `Data.TaggedEnum` machines with guarded transitions in
  `pages/_lib/machines.ts`, table-tested in `machines.test.ts`.
- Styling follows the VICE stack: coatx recipes on `@ilha/ui-sdk` parts,
  StyleX for layout, no Tailwind/daisyUI.

## Routes

- `/` — connect + pair (runner URL entry, scope picker, challenge, exchange)
- `/projects` — keyset-paginated list, detail, sync status, logs tail, events
- `/deploy` — production deploy by SHA (idempotency key) + rollback, build stream
- `/replay` — start/status/diff/display/cancel, D1 schema dump
- `/ci` — runs list/get/log/rerun/cancel
- `/deployments` — targets (production + previews) and paginated deploy history with status/target filters
- `/metrics` — windowed request/latency/CPU counters, per-kind breakdown, app log history
- `/errors` — grouped issues with counts, occurrences, resolve/ignore triage
- `/env` — masked env list, guarded set/delete (secrets never echo after send)
- `/project-settings` — identity fields, domains with verification status, limit overrides
- `/data` — D1 browser/editor, query console, read-only DO inspection, R2 browser/upload/download/delete
- `/settings` — theme picker (from the VICE template)

## Checks

`bun run check` (typecheck, oxlint, oxfmt, tests) and `bun run build`.
Needs the workspace install at the repo root first (sibling `apps/noite`
owns `bun.lock`-adjacent tooling via root `bun install`).
