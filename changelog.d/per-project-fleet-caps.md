### Added

- Per-project fleet CPU and pids caps through `PUT /v2/projects/{id}/limits` (and `PATCH …/settings`, the v1 limits route, and the initial `limits` object on `POST /v2/projects`): `cpuMaxPercent` is the `cpu.max` quota as a percent of one core (`100` = one core), validated between `1` and the install `RUNNER_FLEET_CPU_MAX` ceiling and rendered on the install's period; `pidsMax` is `pids.max`, validated between `64` and `4096` (`FLEET_PIDS_MAX`). Both default to the install values, so existing projects keep today's behavior, and `null` restores them. Swap stays at zero and is not part of the contract.
- The v1 limits view (`GET /v1/apps/{id}/limits`) reports the overrides beside `defaults.cpuMaxPercent`/`cpuMaxPercentMax` and `defaults.pidsMax`/`pidsMaxMax`; `/ready` gains `fleet_limits` with the install `memory_mb`, `cpu_max`, `cpu_max_percent`, `cpu_max_percent_max` and `pids_max` for `make doctor`.
- Fleets apply all three bounds in `ensure_fleet_cgroup`: memory, CPU and pids are read in one per-project row and written as `memory.max`, `cpu.max` and `pids.max` on the fleet's own leaf on spawn. Preview environments inherit their owning project's caps.

### Changed

- Schema 302 adds `app_limit.cpu_max_percent` and `app_limit.pids_max` with an additive, re-runnable `301 → 302` step; older databases upgrade at boot with the pre-migration snapshot.
