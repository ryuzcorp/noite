### Added

- Per-project Void access protection with Noite ID: `GET/PUT /api/v1/projects/{id}/protection` stores `protected` and `allowedGroups` (Noite ID group ids; empty admits every active Noite ID user), and the stock `void project zero-trust status|protect|public|reconcile` routes and operator `/operator/v1/zero-trust` project/status routes are backed by it instead of 501 stubs. Platform-wide `configure`/`disable` answer honest structured refusals because Noite ID is always enabled and Cloudflare Access policies/tokens do not apply.
- Edge interception for Void projects: every project request strips client-sent `void-access-*` headers and neutralizes `Cf-Access-Jwt-Assertion`/`Cf-Access-Token`/`CF_Authorization`; protected hosts redirect browser navigations to Noite ID, answer non-browser requests with `401` JSON, handle `/__noite/auth/callback`, `/__noite/auth/logout` and `/cdn-cgi/access/logout`, set host-only `__Host-noite_access` sessions, inject `Void-Access-Project/Email/Name/Sub/Audience` (audience = project id), and keep identity-bearing responses private and uncached.
- Every Void Worker deploy now injects `__VOID_ACCESS_IDENTITY` alongside `__PROJECT_ID`, so `void/auth` ≥ 1.16 and `@void/edge` sign visitors in with no app configuration. Protection changes apply per request without redeploying.

### Changed

- Void Zero Trust routes no longer answer `501`: project protection, status, reconcile and operator project overrides report real state; the scan-gated public-request bypass reports there is no public request.
