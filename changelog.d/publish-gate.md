### Added

- Publish gate (stack spec §4.6): when `NOITE_PUBLISH_GATE_URL` is set, the runner POSTs each built deploy (coordinates plus the extracted text manifest) to the hook before activation. The hook answers `allow | deny | hold`; requests are HMAC-SHA256-signed, and failures fail the deploy unless `NOITE_PUBLISH_GATE_ON_ERROR=allow`. Unset, the gate is inert.
- Instance accepted-config-keys allowlist (default: the ported Outer vocabulary), overridable with `NOITE_ACCEPTED_CONFIG_KEYS`. Unknown config keys fail the deploy before the install.
- Cloudflare for SaaS custom domains: with `NOITE_CF_API_TOKEN` + `NOITE_CF_ZONE_ID` set, adding a hostname registers it on the zone (`pending` → `active`); a failed CF delete retains the tracking row for the next add/remove to retry, and a hostname echo mismatch fails the claim.
- Sealed env secrets (stack spec §4.8): `POST …/env` with `secret: true` encrypts the value under the instance master key. Sealed values read masked, never reach logs or audit, and only the build, release and fleet inject paths unseal them — the gate manifest carries the built tree, so secrets must not be inlined at build time.
