### Operator action required

- Installs with `NOITE_TENANCY=multi` or `cloud` that set `NOITE_FAROL_SANDBOX_ENABLE` must turn it off before upgrading; the runner now refuses to start with both. Everyone else: none.
- `RUNNER_FLEET_GID` must lie outside the build uid range, like `RUNNER_FLEET_UID`; the defaults are fine.
- The first boot removes the worktrees that failed deploys left behind, which can take a moment on installs with many of them.

### Changed

- The per-run build directory and the root of each project's build cache belong to the runner. Only the source checkout and the contents of the cache belong to the build user.
- Every build step runs with `no_new_privs`, and its processes have ended before the next stage starts. With `NOITE_TENANCY=cloud` a build is refused when the runner can't confirm that.
- A build step's working directory must be inside the project.

### Fixed

- `noite.ci.yaml` builds work with the default umask, including nested directories and BusyBox images.
- Failed and interrupted deploys and CI runs remove their working files.
- The build cache limit holds for very large and very deep caches.
- Sandbox workspace writes accept regular files only, and the workspace quota counts every directory.
- The publish gate reads large files in chunks.
