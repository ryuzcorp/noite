### Changed

- App cookie isolation (`NOITE_COOKIE_ISOLATION`) is now on by default in every multi-tenant install (`NOITE_TENANCY=multi` as well as `hosted`); single-tenancy stays opt-in. An explicit `NOITE_COOKIE_ISOLATION=0` still opts out and reads on `/ready`.
- Fleet processes get a private `TMPDIR` at `{state_dir}/tmp` (mode 0700, owned by the fleet user) instead of sharing the container's `/tmp`.
- Memory use on small hosts is bounded: Caddy runs with `GOMEMLIMIT` 128MiB on hosts with 2 GiB of memory or less and 256MiB otherwise, `cloudflared` gets 128MiB unless the operator sets `GOMEMLIMIT`, the image and Compose default `MALLOC_ARENA_MAX=2` (an operator override wins), telemetry reads and compaction scale their Parquet object cap to host memory (64 MiB up to 4 GiB, 128 MiB up to 8 GiB, 256 MiB above), and a sleeping fleet releases its in-memory log ring.

### Fixed

- The edge cookie writer no longer buffers a whole HTML page to inject the cookie shim: once `<head>` is found or the 256 KiB prefix cap is crossed it flushes the injected prefix and streams the rest, so large or headless pages stay bounded in memory.

### Security

- `fleets/<slug>` and `cache/<slug>` directories are kept at mode 0700 (build and environment parents remain traversable); the runner opens fleet state/tmp dirs and hardened data paths with `O_NOFOLLOW` and applies mode/ownership on the descriptor, so a planted symlink is refused or skipped rather than followed.
- The environment preview cookie is `__Host-noite_preview` on TLS hosts (`__noite_preview` remains on the plain-http localhost base for development); both names are reserved from apps, stripped before requests reach the app, and the `__Host-` cookie takes precedence if both are sent.
