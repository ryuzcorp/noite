### Changed

- Noite Console has no accounts of its own anymore: you sign in with the Noite instance you run through that instance's OAuth + Noite ID passkey operator flow. The same flow connects the instance, reads `GET /api/v1/me` for the operator principal, and maps `(instance origin, principal id)` to a console user. `/setup`, `/signup`, console invitations, console roles, Better Auth passkey management and the `/api/console/*` routes are removed; `/login` now asks for an instance address.
- Console sessions are host-only `__Host-noite_console` cookies (7-day sliding, hourly write, 30-day absolute cap). Fresh verification is tracked per instance (`prompt=login&max_age=0`); destructive actions step up on their target instance and changing a sign-in toggle requires fresh auth from an enabled sign-in instance. Disconnecting your last instance deletes the console account and signs you out.
- Only instances you enable as sign-in keys can sign in. The first sign-in instance is enabled automatically; connected instances start disabled and are toggled on the Account page. The last sign-in instance cannot be disabled or disconnected while other instances remain, and a user-initiated disconnect now deletes the instance connection row.
- The console D1 migration drops the Better Auth/console account tables and adds `console_user`, `console_session` (including `fresh_auth_instance_id`), `instance.principal_id` and `instance.signin_enabled` (unique per `api_origin`), and `oauth_pending.mode`/`return_to`.
- OAuth round-trips use the `__Host-noite_oauth_nonce` cookie on https (plain name only on loopback dev), and console sign-in requires the runner token response `auth_time`.

### Operator action required

- Remove the old console secrets `NOITE_ADMIN_EMAIL`, `CONSOLE_SETUP_TOKEN` and `BETTER_AUTH_SECRET`; only `CONSOLE_VAULT_KEY` (and `CONSOLE_ORIGIN` in production) is needed.
