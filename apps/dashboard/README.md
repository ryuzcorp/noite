# Noite Console (`app.noite.now`)

Hosted multi-instance Noite console: a Void app (Ilha + coatx + StyleX) on
Cloudflare Workers/D1. The console server owns passkey accounts, sessions,
connected-instance metadata, and the encrypted token vault. Users sign in to the
console once and connect any number of Noite instances through each instance's
runner OAuth flow; the browser never sees or stores runner tokens.

The old browser-direct dashboard (in-memory bearer, re-authorize on every
reload, runner URL connect form) has been removed.

## Architecture

```
Browser --HttpOnly cookie + x-noite-console--> app.noite.now (Void Worker)
                                                 |-- /api/auth/*        Better Auth passkey accounts
                                                 |-- /api/me            user + instances + current instance
                                                 |-- /api/instances/*   connect / reconnect / disconnect
                                                 |-- /api/i/:id/*       authenticated proxy (incl. SSE)
                                                 |-- D1                 users/sessions, instance registry, vault, pending OAuth
                                                           |
                                                           +-- Bearer (server-side) --> https://api.<instance>/api/v1/*
```

- **Accounts.** Passkey-only Better Auth, configured through Void's `auth.ts`
  integration and `@better-auth/passkey`. Console accounts carry a Better Auth
  user `role` field (`admin` | `member`, default `member`). While no user
  exists, the first account is registered at `/setup` with the fixed
  `NOITE_ADMIN_EMAIL` identity and becomes the console `admin`; when
  `CONSOLE_SETUP_TOKEN` is also set, the page must present that token
  (constant-time server check). An atomic D1 `console_meta` claim closes setup
  after the first account. Later accounts are created only by accepting an
  admin-created invitation at `/signup?invite=<token>` (the token is stored as
  a SHA-256 hash for 7 days) or while open registration is enabled in the
  Members page (off by default). Console admins list accounts, invite/revoke,
  and flip open registration through `/api/console/*`; non-admins receive 403.
  A user can register multiple passkeys from `/account`.
- **Sessions.** Host-only `HttpOnly`, `SameSite=Lax` cookie (`Secure` on
  `https`), 7-day sliding expiry (refresh writes at most hourly), and a 30-day
  absolute cap enforced in `middleware/03.auth.ts` and session helpers.
  `requireFreshAuth()` requires a passkey assertion (session creation) within
  the last five minutes and gates destructive actions (instance disconnect and
  passkey management).
- **Instance registry + token vault.** D1 table `instance` stores owner, kind
  (`connected` | `managed`), display name, API origin, issuer, endpoints,
  granted scope, status (`ok` | `needs_reconnect` | `unreachable`), and the
  encrypted access/refresh tokens. Tokens are AES-GCM encrypted with WebCrypto
  using the secret `CONSOLE_VAULT_KEY` (base64 of 32 bytes); the GCM AAD is
  `<instanceId>:access` or `<instanceId>:refresh` (legacy instance-id-only
  blobs still decrypt and are re-encrypted on the next write). Token columns
  never leave the server and are never returned by an API response.
- **Connect flow.** `POST /api/instances` validates/normalizes the origin,
  runs the production SSRF guard (public DNS resolution via DNS-over-HTTPS;
  private, loopback, link-local and reserved targets refused), fetches
  `/.well-known/oauth-authorization-server`, requires issuer and endpoints to
  share the instance origin, then stores a 10-minute server-side pending row
  with PKCE verifier and browser-binding nonce cookie. The server (not the
  browser) exchanges the code at `POST <issuer>/oauth/token` and stores the
  tokens. `GET /oauth/callback` validates state, owner, nonce cookie, expiry
  and requires `iss` to match the pending issuer, stores the tokens, marks the
  instance `ok`, and redirects to `/instances?connected=1`. Reconnect re-runs the same flow for an owned
  instance. Disconnect revokes the refresh token at the runner (best effort),
  clears the vault and marks the instance `needs_reconnect`.
- **Proxy.** `/api/i/<instanceId>/*` forwards to `<api origin>/api/v1/*` with
  `Authorization: Bearer <access token>`, forwards only an allowlist of
  request and response headers (no cookies, CORS, or hop-by-hop headers),
  always sets a `sandbox; default-src 'none'` CSP on proxied responses, requires
  the `x-noite-console` header or a same-origin fetch marker on every method,
  enforces ownership and CSRF, and streams request/response bodies so SSE
  log/event streams pass through unbuffered. Access tokens within 60 s of
  expiry are refreshed first. On a 401 the server refreshes once and retries
  only if the request body is replayable (GET/HEAD or buffered up to 1 MiB).
  Destructive runner routes (`DELETE /projects/:id`, `DELETE /members/:id`,
  `POST /projects/:id/tokens`, `DELETE /oidc-trust/:id`, `POST /invites`)
  require fresh passkey auth (`fresh_auth_required`). Refresh is single-flight
  across isolates through a D1 compare-and-swap lease (30 s TTL with the HTTP
  deadline bounded by the remaining lease) so a rotating refresh token is
  never presented twice; `invalid_grant` or a
  lost response clears the vault and marks the instance `needs_reconnect`.
- **CSRF.** Every state-changing `/api/*` request (including proxied non-GET
  and Better Auth POSTs) requires an exact `Origin` match with the console
  origin plus `x-noite-console: 1`; every proxied GET/SSE also requires
  `x-noite-console: 1` or `Sec-Fetch-Site: same-origin`. When `CONSOLE_ORIGIN`
  is set, that pinned origin replaces `request.url` for these checks and for
  OAuth redirect URIs/nonce cookies. The browser uses the single
  `consoleFetch()` wrapper (`pages/_lib/console.ts`), which adds the header and
  same-origin credentials.

## OAuth contract

- Production console client id: `https://app.noite.now`; redirect URI:
  `https://app.noite.now/oauth/callback`.
- Local development uses the runner's pre-known `http://localhost` dev client
  with a loopback redirect (`http://localhost:<port>/oauth/callback`).
- Requested scope: every scope in `pages/_lib/scopes.ts` plus `offline_access`;
  `resource=noite:instance`; authorization code flow with PKCE `S256`.
- The runner may narrow the granted scopes; the granted set from the token
  response `scope` is stored and enforced by the runner per request.
- Token exchange/refresh: `POST <issuer>/oauth/token`, form-encoded,
  `client_id` (public client, no secret), server-side only. Revocation uses
  the discovered `revocation_endpoint`.

## Bindings and secrets

Declared in `void.config.ts` / `env.ts`:

| Name                  | Type                                                               | Purpose                                                                                                                                                                                                                                                                                                |
| --------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `DB`                  | D1 binding (`cloudflare.d1_databases`, database `noite-dashboard`) | Accounts/sessions, `instance`, `oauth_pending`, `console_meta`, and Better Auth tables. Migrations live in `db/migrations/` and are generated with `void db generate`.                                                                                                                                 |
| `NOITE_ADMIN_EMAIL`   | **Secret (required)**                                              | Bootstrap identity for the first passkey account at `/setup`; it must match exactly and gets the console `admin` role. Trimmed and lowercased, validated as an email.                                                                                                                                  |
| `CONSOLE_SETUP_TOKEN` | Optional secret                                                    | Extra one-time setup gate for `/setup?token=...`: when set, the setup request must include it; when unset, `NOITE_ADMIN_EMAIL` alone gates setup. Setup is permanently closed after the first account.                                                                                                 |
| `CONSOLE_VAULT_KEY`   | **Secret (required)**                                              | Base64-encoded 32-byte AES-GCM key for the token vault, e.g. `openssl rand -base64 32`. Rotating it invalidates stored tokens (users reconnect instances).                                                                                                                                             |
| `BETTER_AUTH_SECRET`  | **Secret (used by Better Auth)**                                   | Signing secret for session/WebAuthn cookies. Local development has a fixed dev fallback. `void deploy` automatically provisions and reuses this secret when missing; set it explicitly if you deploy outside Void's auth provisioning. Declared optional in `env.ts` so local dev does not require it. |
| `CONSOLE_ORIGIN`      | Optional server value (e.g. `https://app.noite.now`)               | Pins the public console origin used for CSRF Origin checks, OAuth redirect URIs, and nonce cookies instead of trusting `request.url`. Set it in production so forwarded-host headers cannot change the origin.                                                                                         |
| `CONSOLE_DEV`         | Optional server value (`1`)                                        | Set to `1` only in local development to allow loopback instance targets (e.g. `http://localhost:9080`). Loopback targets are refused when unset, even on a localhost console origin.                                                                                                                   |

Operator steps for a deployment:

```sh
# once, from apps/dashboard, with the project selected/connected
void secret put NOITE_ADMIN_EMAIL     # the console admin email
# optional extra gate:
# void secret put CONSOLE_SETUP_TOKEN  # any high-entropy one-time value
openssl rand -base64 32 | void secret put CONSOLE_VAULT_KEY
# optional/explicit if not letting Void provision it:
# openssl rand -base64 32 | void secret put BETTER_AUTH_SECRET
```

`void deploy` applies pending SQL files from `db/migrations/` automatically.
The CI `dashboard-deploy` job runs `void deploy --platform void --project app`;
its OIDC trust policy has `project:read` and `project:deploy`, which also
allows Void's deploy-time D1 migrations (no `project:data:write` scope is needed
for the normal deploy pipeline).

## Local development

```sh
sh .github/scripts/bun-install.sh --cwd apps/dashboard
cd apps/dashboard
export NOITE_ADMIN_EMAIL="admin@example.com"
export CONSOLE_SETUP_TOKEN="$(openssl rand -base64 24)" # optional extra gate
export CONSOLE_VAULT_KEY="$(openssl rand -base64 32)"
export CONSOLE_DEV=1   # allow the local runner over loopback
vp dev
```

`vp dev` uses the local D1 database managed by Void. Open
`http://localhost:5173/setup` (with `NOITE_ADMIN_EMAIL` and the
optional setup token when configured) to bootstrap the first passkey account (WebAuthn requires a real browser/authenticator), then
use `/instances` to connect a local runner (`http://localhost:9080` is accepted
only with `CONSOLE_DEV=1`). Set `CONSOLE_ORIGIN=https://app.noite.now` in
production to pin CSRF and redirect URIs to the canonical origin instead of
the request URL. `BETTER_AUTH_SECRET` is optional locally.

Checks (CI runs the same):

```sh
bun run check   # vp check (lint/fmt), tests, build, tsc --noEmit
bun run build
```

Tests use `createTestEnv()` from `void/testing` for an in-memory D1 with the
committed migrations; WebAuthn verification is faked only in tests through the
exported passkey option callbacks (no production bypass).

## Pages and API routes

- `/setup` — first-run bootstrap passkey registration for the fixed
  `NOITE_ADMIN_EMAIL` admin account (plus optional setup token).
- `/signup` — invitation (`?invite=<token>`) or open-registration passkey
  sign-up; links to `/login`.
- `/login` — passkey sign-in (safe same-origin `next` redirect).
- `/instances` — connect, reconnect, disconnect, list instances.
- `/account` — passkey list/add/remove and sign out.
- `/` and the existing control-plane pages (`/projects`, `/deploy`,
  `/deployments`, `/metrics`, `/errors`, `/env`, `/data`, `/ci`, `/replay`,
  `/invites`, `/project-settings`, `/settings`) — protected document pages;
  unauthenticated requests redirect to `/login`.
- `GET /api/me` — signed-in user (with `role`), owned instance summaries,
  current instance (`?i=<id>` when owned, else most recently used).
- `GET /api/console/accounts` — admin-only console accounts, pending
  invitations, and open-registration flag.
- `POST /api/console/invitations` — admin-only create invitation, returns the
  one-time `/signup?invite=<token>` link.
- `DELETE /api/console/invitations/:id` — admin-only revoke pending invitation.
- `POST /api/console/open-registration` — admin-only flip open registration.
- `GET|POST /api/instances` — list or start a connect flow.
- `POST /api/instances/:id/reconnect` — start reconnect OAuth flow.
- `DELETE /api/instances/:id` — fresh-passkey-gated disconnect.
- `GET /oauth/callback` — OAuth callback (state + nonce binding).
- `GET|HEAD|POST|PUT|PATCH|DELETE|OPTIONS /api/i/:instanceId/*` — instance
  API proxy.

## Runner API contract

`pages/_lib/api/v1.ts` mirrors `apps/runner/openapi/v1.json` (compared by the
runner's `openapi_snapshot` test; it never rewrites the file — regenerate with
`UPDATE_OPENAPI=1 cargo test --locked openapi_snapshot`). `pages/_lib/runner.ts`
keeps the existing endpoint functions and DTOs but calls the same-origin proxy
base `/api/i/<instanceId>` with the console session cookie.
