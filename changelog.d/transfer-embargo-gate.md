### Added

- Transfer destinations gain a durable `project_write_embargo` row (schema 305): `quarantine`, `staging`, `staged`, `preparing`, `released`, `aborting` and `aborted` phases with an exact operation/generation binding. Every writer gate refuses any phase except `released`; migration `304 -> 305` is additive and probed.

### Operator notes

- This layer is inert: no create path writes an embargo row yet, and the existing `/transfer/import` and `/transfer/import/abandon` routes do not consult it. They remain ungated until the dependent settlement/create layer lands. No release or abort route is live.
- `held` is not proof, no expiry authorizes cleanup or restore, and L1's forward abort CAS is not for wiring; the settlement layer replaces it before exposure.
