### Added

- `GET /v2/usage` build attempts now carry the optional measured `builderMs` on the existing terminal `build_ms` record: the persisted schema-303 `build_stage_ms` (the tenant install/workflow/build-command window only), read from each `deploy`/`project_build` SELECT. A NULL measurement is omitted (unknown: pre-build rejects, crashed runs, rows written before the measurement existed), and a measured sub-millisecond stage is a real `0`. It is never estimated from `value` or `gapMs`; `value` stays the admission-to-terminal wall clock, and `kind`, `source`, `gapMs`, `recordId`, windows, keysets and every other kind are unchanged. Failed terminal attempts report it when stored; in-flight rows never do.
- `/v2/usage` reports `feedVersion: 3`. It is additive on v2: the same stable `recordId`s, `resumeCursor` semantics and revision-checked `d1_bytes` samples, plus the optional `builderMs` field. A v2-shaped consumer reading version `>= 2` keeps working; the version distinguishes a producer that can emit measurements even when a given attempt is unknown.

### Operator action required

- None: no schema migration, quota or billing behaviour changes. Billable use (and any reset/backfill of older attempts) is a separate consumer decision, not implied by this field.
