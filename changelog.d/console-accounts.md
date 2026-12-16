### Operator action required

- Set the new required `NOITE_ADMIN_EMAIL` secret (the console admin identity) before deploying; `CONSOLE_SETUP_TOKEN` is now optional and remains supported as an extra setup gate. The new migration adds `user.role` (default `member`, backfilling existing rows) and `console_invitation`; the first `/setup` registration uses `NOITE_ADMIN_EMAIL` and gets the `admin` role.

### Added

- Console account workflow: passkey accounts carry an `admin` or `member` role; the first `/setup` account is fixed to `NOITE_ADMIN_EMAIL` and becomes admin; admins create one-time `/signup?invite=<token>` invitations (SHA-256 hashed tokens, 7-day expiry), revoke pending invitations, and toggle open registration (off by default) from the Members page through admin-only `/api/console/*` routes. Invitation sign-up accepts once, uses the invitation's role, and is refused after acceptance or expiry.
