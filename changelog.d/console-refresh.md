### Added

- The pre-known first-party clients (`https://app.noite.now` and the `http://localhost` dev client) can request `offline_access` and receive a rotating 30-day refresh token family; each rotation renews the 30-day expiry and replaying a rotated-out token burns the family.
- Authorization requests from those first-party clients are narrowed to the principal's held grants instead of failing `invalid_scope`; the consent page and token response carry the narrowed set, an empty intersection still refuses, and other clients (DCR, CIMD) keep the exact-grant requirement.
