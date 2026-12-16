### Added

- `GET /api/v1/me` reports the authenticated principal, linked Noite ID identity (`sub`, `email`, `name`) and scopes for any instance-scoped grant bearer or live runner session, with `Cache-Control: no-store`; project tokens and project-scoped grants get `403`. Session-scoped scopes list only instance-resource holdings, and a disabled Noite ID user is reported as unlinked.
- `/oauth/token` returns `auth_time` (Unix seconds of the passkey assertion behind the operator session) on authorization-code and refresh-token grants; refresh-family rotations preserve the original assertion time.

### Fixed

- OAuth `/oauth/authorize` honors OIDC `max_age` (invalid values return `invalid_request`): with `max_age` present it always routes through the signed Noite ID operator hand-off instead of minting silently from a runner session or stored consent. Noite ID `/operator/authorize` and the OIDC provider require a passkey assertion no older than `max_age` seconds (email-code sessions never satisfy it; `max_age=0` always forces a fresh passkey assertion), the hand-off state carries a tamper-proof `max_age`, start time and hand-off `sid`, and runner sessions carry the actual passkey assertion time so `max_age` continuation, OAuth consent and OIDC consent share one freshness rule. OIDC ID tokens carry the actual session `auth_time`, refreshed ID tokens keep the original `auth_time`, and the runner schema moves to 310 with a guarded forward migration adding the freshness columns.
