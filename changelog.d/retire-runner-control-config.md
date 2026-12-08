### Removed

- Dead control-plane config: the runner no longer reads `CONTROL_SUBDOMAIN`, `CONTROL_BUNDLE_DIR`, `RUNNER_CONTROL_MEMORY_MB`, `RUNNER_CONTROL_FETCH_TIMEOUT_S`, or the runner-level `BETTER_AUTH_URL` (tenant `BETTER_AUTH_*` app env is unchanged). Operators can delete these lines from `/opt/noite/.env`; unknown leftovers are ignored, and boot no longer refuses `RUNNER_CONTROL_MEMORY_MB` under 128 MiB.
- The retired control UI's hosts: no control host is served anymore, so a retired control label (e.g. `app`) resolves as an ordinary tenant slug for wake, TLS issuance, and access logging. `api.`/`git.` slugs stay reserved.

### Changed

- The instance heartbeat's `users` bucket now counts enabled runner principals (operator, CI and agent identities) from the local database instead of asking the removed control worker. The field stays a closed bucket (`1`, `2-5`, `6-20`, `21+`); the `unknown` value is gone.
