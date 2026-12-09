### Changed

- Service-plane least privilege follow-through: `PUT /v2/projects/{id}/state` is gated by `instance:state`, limit writes by `instance:limits`, and domain add/verify/remove (plus pending-token visibility) by `instance:domains` — `instance:admin` still implies each through the allows wildcard. No `/v2/usage` route exists yet, so `instance:usage` stays defined-but-unwired.
- Cookie isolation defaults on with `NOITE_TENANCY=hosted`: reaching boot with it off means an explicit opt-out, which warns in the boot log and reads on `/ready` beside the tenancy. Opt-in everywhere else; anything but a bool spelling refuses the boot.

### Fixed

- Runner 500 bodies never echo secrets: `ApiError::Internal` renders the generic word while the chain goes to the operator log, so Cloudflare API refusal text, R2 temporary-credential mint failures, and deploy errors cannot leak key material. Pinned by the ported Outer hostile test 12 (plus minter-`Debug` and purge-refusal unit pins).
- The tenant-isolation boot log names the active tenancy.
