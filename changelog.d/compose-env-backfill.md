### Operator action required

- Values already sitting in `.env` for the newly forwarded variables (cookies, Cloudflare, R2, sandbox policy, publish gate, uid layout, quotas, GC knobs) were silently ignored before and now take effect on the next up/recreate: review them first, especially any `*_UID`/`*_GID` override (root `0` now refuses the boot).

### Changed

- `docker/compose.yaml` now forwards every remaining operator variable the runner reads (cookies, Cloudflare purge, credential provider and R2 inputs, Farol sandbox policy, publish gate, uid layout, quotas and GC knobs) as a bare `KEY:` — forwarded only when set, absent from the container when unset, never an empty string. The check script's baseline ratchet is gone: the rule is passed-or-allowlisted-with-a-reason. The platform source loopback ports and the bundled-store root keys stay unpassed on the allowlist (the same `.env` values reach the runner through `AWS_*` interpolation instead).

### Fixed

- A blank `NOITE_COOKIE_PREFIX` keeps the `__Host-n.` default instead of refusing the boot, like every other reader's blank-means-unset. An explicit non-`__Host-` value still refuses the boot naming the var.
