### Operator action required

- Add a DNS (or proxied Cloudflare) record for `id.<base>` alongside `app`, `api` and `git` so `https://id.<base>` resolves. Noite ID is always on and needs no env var to enable; email sign-in codes use the shared `NOITE_SMTP_*` and `NOITE_EMAIL_DOMAIN` settings when SMTP is configured.

### Added

- Noite ID: a per-instance passkey identity provider modeled on Pocket ID, served at `https://id.<base>` with end users stored separately from operator principals. Passkey-only sign-in and sign-up pages, closed sign-up by default with admin invitation links, an account page for managing passkeys and connected apps, and email login codes when SMTP is configured.
- Standards OIDC provider on `id.<base>`: `/.well-known/openid-configuration`, `/authorize` (code flow, PKCE S256, `nonce`, `state`, `prompt`), `/token` (`authorization_code` and rotating `refresh_token`, `client_secret_basic`, `client_secret_post`, public clients with PKCE), `/userinfo`, `/jwks` (ES256 keys sealed with the instance master key, rotation supported), and `/end_session`. Scopes `openid profile email groups` map to `sub`, `email`, `email_verified`, `name`, `preferred_username` and `groups`. Clients support Pocket ID wildcard redirect rules, public/confidential modes, allowed groups (a new client with no groups and not open to all admits nobody) and a first-use consent screen.
- Admin API under `/api/v1/identity/*` (`instance:admin`): users (create/update/disable/enable/delete), groups and memberships, OIDC clients (create, rotate secret shown once, delete), sign-up setting, invitations, and signing-key rotation; included in the OpenAPI snapshot.
- Edge identity hand-off: `GET /edge/authorize` on `id.<base>` plus the `identity::edge::{redeem_code, create_session, resolve_session, revoke_session, user_groups}` contract for project protection (one-time codes bound to project and host with 60 s expiry; host-bound edge sessions with 24 h sliding / 30 d absolute expiry and disabled-user checks). The `id` slug is reserved and `id.<base>` is routed by the edge table.

### Changed

- `id.<base>` joins `api.<base>` and `git.<base>` as a platform host; no project can take the `id` slug.
