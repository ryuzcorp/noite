### Fixed

- Hosted project uids (`RUNNER_APP_UID_BASE` + `RUNNER_APP_UID_RANGE`) are now written to `/etc/passwd` and `/etc/group` at runner boot when running as root, instead of relying on the image's baked build range alone. Node's `os.userInfo()` throws for a uid with no entry, which failed every Node-based tenant build (Astro, VITE/VICE) in hosted tenancy. Existing entries are preserved byte-for-byte, restarts add nothing, an out-of-bounds range refuses the boot, and a non-root dev runner skips the step.
