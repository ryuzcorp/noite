### Added

- Console screens for beta.9: Instance → Identity (Noite ID users, pending invitations, groups with membership sheet, OIDC apps with one-time secrets and Void connection snippets, open sign-up and signing-key rotation), Project → Access (Noite ID project protection with allowed groups), and Project → Email (default sender, permanent alias, monthly usage, verified recipients, custom domains with DNS TXT verification, and 30-day logs).
- `GET /api/v1/instance` reports configured AI (`enabled`, `upstreamHost`, alias count), Email (`enabled`, `domain`, recipient policy, limits) and the Noite ID issuer as status rows on the Instance page.
- The console proxy allowlists `/api/i/<instance>/void/projects/<id>/email/*` to the instance API root with the same bearer, CSRF and response sanitizing as `/api/v1`.
- `/api/v1/identity/users` includes `passkeyCount` for the Identity users table.
