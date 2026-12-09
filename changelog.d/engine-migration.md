### Added

- `docker/migrate-engine.sh` moves an existing install between Docker and rootful Podman: it takes an encrypted backup, copies and verifies every volume (names, metadata and content), switches `.env`, and starts the stack on the new engine (about 10 s of downtime in rehearsal). `--to docker` rolls back, `--dry-run` only reports, and Docker stays installed until `--finalize`. The `engine-migration` workflow rehearses the full Docker → Podman → Docker → Podman cycle, including the sandbox spec on the migrated stack.
