# Noite Console (`app.noite.now`)

Hosted multi-instance Noite console: a Void app (Ilha + coatx + StyleX) on
Cloudflare Workers/D1. The console has no accounts of its own: you sign in with
the Noite instance you run through that instance's OAuth + Noite ID passkey
operator flow, and the same flow connects the instance. The console server owns
sessions, connected-instance metadata, and the encrypted token vault; the
browser never sees or stores runner tokens.

## Architecture

```
Browser --HttpOnly cookie + x-noite-console--> app.noite.now (Void Worker)
                                                 |-- /api/auth/*        sign-in / step-up / sign-out
                                                 |-- /api/me            user + session + instances
                                                 |-- /api/instances/*   connect / reconnect / disconnect
                                                 |-- /api/i/:id/*       authenticated proxy (incl. SSE)
                                                 |-- D1                 console users/sessions, instance registry, vault, pending OAuth
                                                           |
                                                           +-- Bearer (server-side) --> https://api.<instance>/api/v1/*
```

- **Sign-in.** `POST /api/auth/signin { instanceUrl, next? }` normalizes the
  origin (accepting a bare host such as `noite.now` and retrying
  `https://api.<host>` when discovery fails on a non-`api.` host), starts a
  `signin` pending OAuth row, and redirects through the instance. On the
  callback the console exchanges the code, calls `GET <apiOrigin>/api/v1/me`
  with the new access token, and refuses `identity_unavailable` when the
  identity or `principal.id` is missing. Only instances with
  `signin_enabled = 1` are sign-in keys; a matching `(api_origin, principal_id)`
  row without it is refused with `signin_not_enabled`, and a matching enabled
  row signs in as its owner with rotated tokens. Otherwise the console creates a
  `console_user` and a `signin_enabled = 1` instance atomically with
  `db.batch`; on a UNIQUE race it re-reads the winning owner and signs in as
  them. The callback requires the token response `auth_time`, starts a session
  with `fresh_auth_at = min(auth_time * 1000, now)` and
  `fresh_auth_instance_id` set to the signed-in instance, deletes any session
  behind the incoming cookie, and returns to `return_to` or `/instances`.
- **Console identity model.** `console_user` (`id`, `display_name`, nullable
  `email`, timestamps), `console_session` (`id`, SHA-256 `token_hash`, `user_id`,
  `created_at`, `fresh_auth_at`, `fresh_auth_instance_id`, `last_seen_at`,
  `expires_at`), `instance.principal_id` and `instance.signin_enabled` with a
  unique `(api_origin, principal_id)` index, and `oauth_pending.mode` (`signin`
  | `connect` | `reconnect` | `stepup`) plus `return_to`. There are no console
  roles or invitations.
- **Sessions.** Host-only `__Host-noite_console` cookie: `HttpOnly`, `Secure`,
  `SameSite=Lax`, `Path=/`. The cookie value is a 32-byte random token; only its
  SHA-256 hash is stored in D1. Sessions slide for 7 days (at most one expiry
  write per hour) and are capped at 30 days absolute. `requireFreshAuth(instanceId)`
  requires `fresh_auth_at` within the last five minutes (future values beyond
  60 s of skew are stale) bound to `fresh_auth_instance_id === instanceId`; it
  gates the target instance's disconnect and destructive runner proxy routes.
  Account-level sign-in toggles accept fresh auth from any instance currently
  marked `signin_enabled = 1`. A step-up (`POST /api/auth/stepup { instanceId?,
  next }`) runs the instance authorize flow with `prompt=login&max_age=0`; the
  callback requires the token response `auth_time >=` the pending row's
  `created_at` seconds, verifies the same console user and principal, sets
  `fresh_auth_at = now` and `fresh_auth_instance_id = <target instance>`, stores
  the rotated tokens, and returns to `next`. Sign-out deletes the session row
  and clears the cookie. Responses that resolved a session carry
  `cache-control: no-store`.
- **Nonce cookie.** OAuth round-trips bind the browser with
  `__Host-noite_oauth_nonce` (`Secure`, `Path=/`, `HttpOnly`, `SameSite=Lax`) on
  production origins; loopback development keeps the plain
  `noite_oauth_nonce` name.
- **Instance registry + token vault.** D1 table `instance` stores owner,
  principal id, kind (`connected` | `managed`), display name, API origin,
  issuer, endpoints, granted scope, status (`ok` | `needs_reconnect` |
  `unreachable`), and the encrypted access/refresh tokens. Tokens are AES-GCM
  encrypted with WebCrypto using the secret `CONSOLE_VAULT_KEY` (base64 of 32
  bytes); the GCM AAD is `<instanceId>:access` or `<instanceId>:refresh`.
  Token columns never leave the server and are never returned by an API
  response.
- **Connect, reconnect, disconnect.** `POST /api/instances` (signed in) and
  `POST /api/instances/:id/reconnect` validate/normalize the origin, run the
  production SSRF guard (public DNS resolution via DNS-over-HTTPS; private,
  loopback, link-local and reserved targets refused), fetch
  `/.well-known/oauth-authorization-server`, require issuer and endpoints to
  share the instance origin, and store a 10-minute server-side pending row with
  PKCE verifier and browser-binding nonce cookie. The callback validates state,
  owner, nonce cookie, expiry and `iss`, exchanges the code server-side, and
  calls `/api/v1/me`. Connect adds new instances with `signin_enabled = 0` and
  refuses `instance_claimed` when the `(api_origin, principal_id)` pair belongs
  to another console user; reconnect refuses `principal_mismatch` when the
  returned principal differs from the stored one. The Account page's per-instance
  Sign-in toggle (`PATCH /api/instances/:id { signinEnabled }`) needs fresh auth
  from an already enabled sign-in instance; the last sign-in instance cannot be
  disabled (`last_signin_instance`). A user-initiated disconnect revokes the
  refresh token best-effort and deletes the instance row. Disconnecting the last
  sign-in instance while other instances remain is refused
  (`last_signin_instance`); disconnecting the user's only instance deletes the
  console user, all its sessions and its instances (signing out).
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
  require fresh instance auth (`fresh_auth_required`). Refresh is single-flight
  across isolates through a D1 compare-and-swap lease (30 s TTL with the HTTP
  deadline bounded by the remaining lease) so a rotating refresh token is
  never presented twice; `invalid_grant` or a
  lost response clears the vault and marks the instance `needs_reconnect`.
- **CSRF.** Every state-changing `/api/*` request (including proxied non-GET
  and auth POSTs) requires an exact `Origin` match with the console origin plus
  `x-noite-console: 1`; every proxied GET/SSE also requires
  `x-noite-console: 1` or `Sec-Fetch-Site: same-origin`. When `CONSOLE_ORIGIN`
  is set, that pinned origin replaces `request.url` for these checks and for
  OAuth redirect URIs/nonce cookies. The browser uses the single
  `consoleFetch()` wrapper (`pages/_console/console.ts`), which adds the header and
  same-origin credentials.

## OAuth contract

- Production console client id: `https://app.noite.now`; redirect URI:
  `https://app.noite.now/oauth/callback`.
- Local development uses the runner's pre-known `http://localhost` dev client
  with a loopback redirect (`http://localhost:<port>/oauth/callback`).
- Requested scope: every scope in `pages/_identity/scopes.ts` plus `offline_access`;
  `resource=noite:instance`; authorization code flow with PKCE `S256`.
- Step-up authorize requests add `prompt=login&max_age=0`.
- The runner may narrow the granted scopes; the granted set from the token
  response `scope` is stored and enforced by the runner per request.
- Token exchange/refresh: `POST <issuer>/oauth/token`, form-encoded,
  `client_id` (public client, no secret), server-side only. Revocation uses
  the discovered `revocation_endpoint`.

## Bindings and secrets

Declared in `void.config.ts` / `env.ts`:

| Name                | Type                                                               | Purpose                                                                                                                                                                                                        |
| ------------------- | ------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `DB`                | D1 binding (`cloudflare.d1_databases`, database `noite-dashboard`) | Console users/sessions, `instance`, `oauth_pending`. Migrations live in `db/migrations/` and are generated with `void db generate`.                                                                            |
| `CONSOLE_VAULT_KEY` | **Secret (required)**                                              | Base64-encoded 32-byte AES-GCM key for the token vault, e.g. `openssl rand -base64 32`. Rotating it invalidates stored tokens (users reconnect instances).                                                     |
| `CONSOLE_ORIGIN`    | Optional server value (e.g. `https://app.noite.now`)               | Pins the public console origin used for CSRF Origin checks, OAuth redirect URIs, and nonce cookies instead of trusting `request.url`. Set it in production so forwarded-host headers cannot change the origin. |
| `CONSOLE_DEV`       | Optional server value (`1`)                                        | Set to `1` only in local development to allow loopback instance targets (e.g. `http://localhost:9080`). Loopback targets are refused when unset, even on a localhost console origin.                           |

Operator steps for a deployment:

```sh
# once, from apps/dashboard, with the project selected/connected
openssl rand -base64 32 | void secret put CONSOLE_VAULT_KEY
```

Remove any old `NOITE_ADMIN_EMAIL`, `CONSOLE_SETUP_TOKEN` and
`BETTER_AUTH_SECRET` console secrets: this version has no Better Auth accounts,
setup route or session signing secret.

`void deploy` applies pending SQL files from `db/migrations/` automatically.
The CI `dashboard-deploy` job runs `void deploy --platform void --project app`;
its OIDC trust policy has `project:read` and `project:deploy`, which also
allows Void's deploy-time D1 migrations (no `project:data:write` scope is needed
for the normal deploy pipeline).

## Local development

```sh
sh .github/scripts/bun-install.sh --cwd apps/dashboard
cd apps/dashboard
export CONSOLE_VAULT_KEY="$(openssl rand -base64 32)"
export CONSOLE_DEV=1   # allow the local runner over loopback
vp dev
```

`vp dev` uses the local D1 database managed by Void. Open
`http://localhost:5173/login`, enter the API origin of a local runner
(`http://localhost:9080` is accepted only with `CONSOLE_DEV=1`), and sign in
through its Noite ID passkey flow (WebAuthn requires a real
browser/authenticator). Set `CONSOLE_ORIGIN=https://app.noite.now` in
production to pin CSRF and redirect URIs to the canonical origin instead of the
request URL.

Checks (CI runs the same):

```sh
bun run check   # vp check (lint/fmt), tests, build, tsc --noEmit
bun run build
```

Tests use `createTestEnv()` from `void/testing` for an in-memory D1 with the
committed migrations; callback tests mock the runner's `/oauth/token` and
`/api/v1/me` responses.

## Pages and API routes

- `/login` — instance sign-in (`POST /api/auth/signin`), safe same-origin
  `next` redirect; remembers the last instance in `localStorage`.
- `/instances` — connect, reconnect, disconnect, list instances; disconnecting
  the last instance warns and signs out.
- `/account` — signed-in name/email, connected instances with per-instance
  Sign-in toggles (the last sign-in instance is locked on), and sign out.
- `/` and the existing control-plane pages (`/projects`, `/deploy`,
  `/deployments`, `/metrics`, `/errors`, `/env`, `/data`, `/ci`, `/replay`,
  `/invites`, `/project-settings`, `/settings`) — protected document pages;
  unauthenticated requests redirect to `/login`.
- `GET /api/me` — signed-in user (`{ id, name, email }`), session metadata,
  owned instance summaries, current instance (`?i=<id>` when owned, else most
  recently used).
- `POST /api/auth/signin` — start a signed-out instance sign-in/connect flow.
- `POST /api/auth/stepup` — start fresh passkey verification for the current
  user's instance (`prompt=login&max_age=0`).
- `POST /api/auth/signout` — delete the current session and clear the cookie.
- `GET|POST /api/instances` — list or start a connect flow.
- `POST /api/instances/:id/reconnect` — start reconnect OAuth flow.
- `PATCH /api/instances/:id` — fresh-auth-gated sign-in toggle.
- `DELETE /api/instances/:id` — fresh-auth-gated disconnect; deletes the
  instance row, or the account and signs out when it was the last instance.
- `GET /oauth/callback` — OAuth callback for signin/connect/reconnect/step-up
  (state + nonce binding).
- `GET|HEAD|POST|PUT|PATCH|DELETE|OPTIONS /api/i/:instanceId/*` — instance
  API proxy.

## Runner API contract

`pages/_shared/runner/api.ts` mirrors `apps/runner/openapi/v1.json` (compared by the
runner's `openapi_snapshot` test; it never rewrites the file — regenerate with
`UPDATE_OPENAPI=1 cargo test --locked openapi_snapshot`). Each context's
`client.ts` keeps the existing endpoint functions and DTOs but calls the
same-origin proxy base `/api/i/<instanceId>` with the console session cookie.
