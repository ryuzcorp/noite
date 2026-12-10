### Added

- **Measured builder-stage time per build.** Every deployed build and non-serving build check now persists `build_stage_ms` on its `deploy`/`project_build` row: the monotonic wall time of the shared tenant builder stage (CI workflow, package install, and build command) from its first step to that stage finishing or failing. It excludes queue/scheduler wait, source fetch, sandbox setup, deploy-root validation, migrations, release, activation and operator delay, so it is not the admission-to-terminal `build_ms` span. Unknown stays NULL — no builder step ran, the tree had nothing to build, a pre-build check rejected it, or the process crashed or its future was cut mid-stage — and only a measured sub-millisecond stage is `0`. Schema version 303 adds the nullable columns with an additive, re-runnable migration. The usage feed is unchanged here; the wire kind and Outer billing follow separately.

### Operator action required

- None: an existing 0.3.x data volume migrates in place at boot (the pre-step snapshot is written beside the database).
