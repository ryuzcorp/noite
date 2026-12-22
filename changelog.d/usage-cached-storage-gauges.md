### Fixed

- `GET /api/v1/usage` no longer times out on installs with many projects or a remote object store. `durable_bytes` and `r2_bytes` now come from a background sample taken about once an hour per project, instead of listing the bucket on every request, and carry `sampledAt`. They are absent for the first few minutes after a boot or a new hour, until the project is sampled. Projects above 100,000 objects are now measured too; they used to be left out.
