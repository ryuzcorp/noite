### Added

- `GET /api/v1/me` reports the authenticated principal, linked Noite ID identity (`sub`, `email`, `name`) and scopes for any instance-scoped grant bearer or live runner session, with `Cache-Control: no-store`; project tokens and project-scoped grants get `403`.

### Fixed

- OAuth `/oauth/authorize` honors OIDC `max_age` (invalid values return `invalid_request`): with `max_age` present it always routes through the signed Noite ID operator hand-off instead of minting silently from a runner session or stored consent. Noite ID `/operator/authorize` and the OIDC provider require a passkey assertion no older than `max_age` seconds (email-code sessions never satisfy it; `max_age=0` always forces a fresh passkey assertion), the hand-off state carries a tamper-proof `max_age` and start time, and OIDC ID tokens carry the actual session `auth_time`.
