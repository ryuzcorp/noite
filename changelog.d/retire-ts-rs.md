### Removed

- ts-rs bindings export: the runner no longer depends on `ts-rs`, `apps/runner/.cargo/config.toml` is gone, and the `types` CI job is removed. The REST boundary shapes in `apps/noite/src/lib/runner-types/` stay checked in as static TypeScript until the control UI is deleted.
