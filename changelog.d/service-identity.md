### Added

- Service identity for the program acting for a whole install (stack spec §4.3): a new `service` principal kind (`noite-runner admin principal create --kind service`) holding one long-lived instance grant with a closed scope set — `instance:projects`, `instance:limits`, `instance:state`, `instance:domains`, `instance:usage`, `instance:grants`, `instance:audit`. It is never `instance:admin` and cannot create principals, invites, or OIDC trust.
- `POST /v2/grants` mints a short-lived project-scoped bearer for one action: TTL at most 15 minutes (and never past the caller's own grant), scopes limited to what the caller holds on the project and never `project:sandbox`, with a required label (e.g. `mcp:commit`). The bearer is shown once; mints and refusals are audited.
- Service-plane project lifecycle: `POST /v2/projects` (required `idempotencyKey` — retries return the first call's project), `?label=k=v` filtering, `PATCH …/labels` (at most 16 entries), and `DELETE`, which purges git, fleets, data, domains, and cache through the app-delete path.
- `GET /v2/audit`: cursor-paged audit reads for the service principal, served exactly as written (never a bearer or secret); the read itself is audited.

### Changed

- The runner database is now stamped **301**: new `project_label` and `project_create_idempotency` tables plus the `service` principal kind. Upgrade is automatic with a `VACUUM INTO` pre-upgrade snapshot beside the live file, but **rolling back to an older image needs the pre-upgrade backup** — restore it before starting the older binary.
- `instance:limits`, `instance:state`, `instance:domains`, and `instance:usage` scopes are defined but their routes still require `instance:admin` until the peer slices wire the narrow scopes.
