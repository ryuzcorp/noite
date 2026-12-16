### Changed

- Noite Console has no accounts of its own anymore: you sign in with the Noite instance you run through that instance's OAuth + Noite ID passkey operator flow. The same flow connects the instance, reads `GET /api/v1/me` for the operator principal, and maps `(instance origin, principal id)` to a console user. `/setup`, `/signup`, console invitations, console roles, Better Auth passkey management and the `/api/console/*` routes are removed; `/login` now asks for an instance address.
- Console sessions are host-only `__Host-noite_console` cookies (7-day sliding, hourly write, 30-day absolute cap). Destructive actions require a fresh passkey step-up (`prompt=login&max_age=0`) through the instance; disconnecting your last instance deletes the console account and signs you out.
- The console D1 migration drops the Better Auth/console account tables and adds `console_user`, `console_session`, `instance.principal_id` (unique per `api_origin`), and `oauth_pending.mode`/`return_to`.

### Operator action required

- Remove the old console secrets `NOITE_ADMIN_EMAIL`, `CONSOLE_SETUP_TOKEN` and `BETTER_AUTH_SECRET`; only `CONSOLE_VAULT_KEY` (and `CONSOLE_ORIGIN` in production) is needed.
