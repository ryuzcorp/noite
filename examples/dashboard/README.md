# Noite third-party dashboard (example)

Minimal runnable browser client that talks **directly** to a runner `/api/v1` API — the same contract as `app.noite.now`, with no proxy server in between. Single file (`index.html`), no dependencies, no build step, no backend: every runner call is a `fetch()` from the browser.

Scope is deliberately narrow: pair via OAuth 2.0 + S256 PKCE, then project reads only (`GET /api/v1/projects` with keyset `limit`/`cursor` → `projects`/`nextCursor`, plus get-one `GET /api/v1/projects/{id}`). This is **not** ops parity — no deploys, env vars, D1/R2/DO, logs, or MCP.

## Run against a real runner

1. **Serve this directory over loopback HTTP** (required: `crypto.subtle` for PKCE needs a secure context, and `file://` has no CORS origin):
   ```sh
   cd examples/dashboard
   python3 -m http.server 8000 --bind 127.0.0.1
   ```
   then open `http://localhost:8000`.
2. **Allow that origin on the runner.** The runner's `/api/v1` API only answers browser origins in its allowlist (`https://app.noite.now` plus `NOITE_DASHBOARD_ORIGINS`). Set on the runner host, e.g.:
   ```sh
   NOITE_DASHBOARD_ORIGINS=https://dashboard.example.com,http://localhost:8000
   ```
   Canonical origins only; plain HTTP is accepted only for loopback.
3. **Pair.** In the page: enter the runner API base (step 1), generate a challenge (step 2) — the page prints the exact approval command:
   ```sh
   noite-runner admin approve create --principal <id> \
     --instance \
     --scope project:read \
     --challenge <code_challenge>
   ```
   Run it on the runner host over the mode-0600 Unix admin socket, paste the printed one-use `ap_…` code into the page, and exchange it. There is no authorization redirect: `redirect_uri` is refused; code and verifier travel in the POST body only. Use `--project <project-id>` instead of `--instance` to grant read access to only one project. To select a different runner, unpair and reload the page.
4. **List + inspect.** List projects (page size 1–100, more pages via the returned `nextCursor`), click a row to GET that project (identity, `status`, `desiredState`, `servingSha`). Unpair revokes the grant.

Requires a runner build with `POST /api/v1/pairing/token` and `POST /api/v1/pairing/revoke` mounted (SPEC-V2 §4.3).

## Connection proof

The page keeps an append-only **request log**: method, URL, HTTP status, round-trip ms, and a one-line summary of every runner call. A green `GET …/api/v1/projects → 200` entry showing real project JSON is the proof the browser reached the runner directly — no dashboard server was involved.

## Security properties (enforced by the page)

- Grant, pairing code, and PKCE verifier live in JS variables only — never in `localStorage`, cookies, or a URL. Unpairing (or closing the tab) drops them. The full bearer is never displayed, only grant metadata.
- Non-HTTPS API URLs are refused unless the host is loopback (`localhost`, `127.0.0.1`, `::1`).
- Scope is pinned server-side at approval time; redemption cannot widen it.
- There is no server component here to configure or leak through: this directory is static files. Do not add one — fetching any API from a server would break the third-party trust model (runner secrets must never traverse foreign infrastructure).
