### Added

- `POST /api/v1/projects/{id}/builds` accepts an optional `script`: a `package.json` script _name_ (`^[a-z0-9][a-z0-9:_-]{0,63}$`, else 400) the worker runs after the build stage validates, in the build step's own sandbox (per-app uid, build cgroup, filtered env, step timeout, work quota, cache rules). A failing script fails the build (the error is `<name> failed`, with the script's own output closing the log); a name the manifest does not carry reports `missing` and the build alone decides; omitting `script` behaves exactly as before, including the idempotency body hash. The receipt carries `script: {name, status}` (`pending`, `passed`, `failed` or `missing`), absent when no script was requested. With `noite.ci.yaml` the script runs the same way in the same containment after CI's `dist/` validates, and is `missing` only when `package.json` names no such script. Deploys never run it.
- Tenant step output (build, check-script and release-command steps) is drained with a bounded in-memory tail (24 KiB per stream, same bytes the log kept before): a step printing hundreds of megabytes no longer grows the runner, and the truncation flag still marks the row.

### Operator action required

- Schema 313 adds the build check-script columns: going back to beta.32 afterwards needs a restore from a pre-upgrade backup (or the pre-312 snapshot), never the beta.32 binary against the migrated database.
