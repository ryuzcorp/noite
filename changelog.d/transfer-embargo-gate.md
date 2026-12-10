### Added

- Transfer destinations gain a durable `project_write_embargo` row (schema 305): `quarantine`, `staging`, `staged`, `preparing`, `released`, `aborting` and `aborted` phases with an exact operation/generation binding. Every wired writer gate refuses any phase except `released`; migration `304 -> 305` is additive and probed.

### Operator notes

- `/transfer/import` and `/transfer/import/abandon` now require the destination write embargo created by `writeEmbargo`; admin edge-state changes and desired-state patches are refused while an embargo blocks. `quarantine`, `aborted` and `aborting` destinations can be deleted as their guarded exit. No release or direct abort route is live.
- `held` is not proof, no expiry authorizes cleanup or restore, and an abort deletes only after the staged copy is cleared and no staging effect remains unsettled.
