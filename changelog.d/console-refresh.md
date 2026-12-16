### Added

- The pre-known first-party console client (`https://app.noite.now`, shown as "Noite Console") can request `offline_access` and receive a rotating 30-day refresh token family; each rotation renews the 30-day expiry and replaying a rotated-out token burns the family. The `http://localhost` dev client gets the same only when the runner's public origin is loopback, with its redirect path pinned to `/oauth/callback`.
- Authorization requests from those first-party clients are narrowed to the principal's held grants instead of failing `invalid_scope`; the consent page and token response carry the narrowed set, an empty intersection still refuses, and other clients (DCR, CIMD) keep the exact-grant requirement.

### Fixed

- Declining `offline_access` is recorded in consent, so a later silent (`prompt=none`) or first-party auto-approval request cannot mint a refresh token without renewed approval.
- Revoking an entitlement or disabling a principal now revokes that principal's OAuth refresh families; refresh-family minting and rotation require standing holdings (entitlements plus non-expiring bearers), so a temporary access bearer cannot justify or sustain a refresh family.
