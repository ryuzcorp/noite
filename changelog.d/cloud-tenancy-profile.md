### Changed

- `NOITE_TENANCY=cloud` replaces the old `hosted` profile as the full managed-cloud platform tenancy: per-project fleets/builds uids, fail-closed readiness, and required scoped bucket credentials, with every Noite platform surface available (MCP, Replay, sandboxes, GitHub App, OIDC trust, human sign-in/OAuth/console, pairing, invites). Public platform hosts (`api.`, `git.`, `id.`) serve through external or tunnel ingress when `NOITE_TUNNEL_PUBLIC_API=grants`; `/ready` reports `tenancy: "cloud"` without a `hosted` block.
- `NOITE_TENANCY` now rejects unknown non-empty values at boot instead of falling back; `hosted` is not aliased. Plain `gitUrl`/source visibility remains available in grants mode.

### Removed

- The `hosted` tenancy name, tenancy-based route refusals and loopback-only human auth gates, and `/ready`'s `hosted` object.
- The temporary `/v2` API compatibility tests and comments; archives require `project:read` only (a deploy-only grant no longer reads source archives).

### Operator action required

- Replace `NOITE_TENANCY=hosted` with `NOITE_TENANCY=cloud` in `.env` and compose overrides before upgrading; the runner refuses `hosted` at boot.
