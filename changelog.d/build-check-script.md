### Added

- `POST /api/v1/projects/{id}/builds` accepts an optional `script`: a `package.json` script to run after the build validates. A failing script fails the build, and the receipt reports its outcome; deploys never run it.
- Steps that print huge logs no longer grow the runner; truncated logs are still marked as truncated.

### Operator action required

- Schema 313 adds the build check-script columns: going back to beta.32 afterwards needs a restore from a pre-upgrade backup (or the pre-312 snapshot), never the beta.32 binary against the migrated database.
