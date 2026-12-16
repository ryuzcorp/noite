### Operator action required

- Human operators no longer use runner-hosted passkeys or `/auth/enroll` / `/auth/recover` links. Sign in through Noite ID (`https://id.<base>`): `admin init` prints a one-time signup link for a fresh install, `admin invite` / `POST /api/v1/invites` create links for new principals, and `admin recover --principal <id>` prints a one-time recovery link for an already-linked operator. Existing grants and entitlements stay, but old operator passkey credentials and enroll/recover links stop working; on an existing install, register the Noite ID account and link it to the operator principal with a new invitation/bootstrap flow.
- Hosted mode still refuses human sign-in as before.

### Added

- Noite ID operator sign-in: human operator principals link one-to-one to a Noite ID user (`principal_identity`). `/auth/*` flows, OAuth consent (`/oauth/authorize`, used by the console and `void login`), CLI/device approval, and invitations redirect to `https://id.<base>/operator/authorize?return_to=…&state=…`; Noite ID authenticates with a passkey, checks the link and enabled principal, and returns to `https://api.<base>/auth/callback?code=…&state=…` with a single-use 60-second code bound to the API origin. The runner redeems it internally and issues the existing `__Host-noite_session` cookie with unchanged lifetimes; logout also offers signing out of Noite ID.
- One-time bootstrap, invitation and recovery links: `admin init` creates the first `instance:admin` operator principal plus a Noite ID signup link; `admin invite` and `/api/v1/invites` create a linked principal and its grants; `admin recover --principal <id>` prints a Noite ID recovery link that adds a passkey to the linked user and revokes old passkeys and sessions under Noite ID takeover rules.

### Removed

- Operator WebAuthn/passkey ceremonies, the `passkey_credential` and runner credential tables, enroll/recover token kinds, pages and routes (`/auth/enroll`, `/auth/redeem`, `/auth/register/*`, `/auth/login/options|complete`, `/auth/invites/redeem/*`, `/auth/passkeys/*`), plus their tests, docs and OpenAPI entries. Non-human principals (service, CI, agent) are unchanged.
