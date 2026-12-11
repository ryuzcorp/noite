### Added

- Transfer destinations gain a durable `project_write_embargo` row (schema 305): `quarantine`, `staging`, `staged`, `preparing`, `released`, `aborting` and `aborted` phases with an exact operation/generation binding. Every wired writer gate refuses any phase except `released`; migration `304 -> 305` is additive and probed.

### Operator notes

- `/transfer/import` and `/transfer/import/abandon` now require the destination write embargo created by `writeEmbargo`; admin edge-state changes and desired-state patches are refused while an embargo blocks. A pre-effect failure returns the same binding to `quarantine`; an abort over fully acknowledged effects clears and reaches `aborted`; any effect launched without a definitive reply keeps its durable row armed and answers `transfer_claim_unsettled`, blocking reclaim, abort and delete. `quarantine`, `aborted` and `released` destinations can be deleted through the guarded exit only when no data intent is armed; `aborting` must be finished by the transfer cleanup. No release or direct abort-to-release route is live.
- `held` is not proof, no expiry authorizes cleanup or restore, and each destination mutation is armed immediately before launch and cleared only by that call's successful reply (including awaited Git deletes). A lost acknowledgement, timeout, database error, list or unreadable credential list never counts as settled; the destination is preserved for operator inspection and there is no public route that trades that safety for availability.
