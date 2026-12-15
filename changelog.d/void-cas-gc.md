### Operator action required

- Schema migration 308 runs on boot and adds the Void CAS GC tables (`void_deployment_blob`, `void_cas_pin`, `void_cas_usage`, `void_cas_gc_hour`, `void_cas_gc_state`); a pre-migration copy `<db>.pre-307.sqlite` is written first. Downgrading to 0.3.0-beta.6 after boot is unsupported.
- New optional env knobs: `RUNNER_VOID_CAS_GC_S` (sweep interval, default `3600`, `0` disables), `RUNNER_VOID_CAS_RETENTION_S` (minimum age before an unreferenced CAS blob is deleted, default `604800` = 7 days, minimum `1800`), and `RUNNER_VOID_CAS_GC_BATCH` (maximum blobs deleted per tick, default `250`).

### Fixed

- Void upload CAS blobs are now garbage-collected instead of accumulating forever: unreferenced worker modules, assets and original-source archives older than the retention window are deleted once no live deployment, rollback candidate, unexpired upload row or finalize pin references them. Deleting a Void project makes a best-effort wipe of the project's CAS prefixes and metadata; the CAS GC reclaims any residue after retention. Pruned deployments' metadata rows and expired staging/upload rows are cleaned up. Per-project CAS inventory and GC deletions are exposed in the usage feed (`void_cas_bytes`, `void_cas_blobs`, `void_cas_gc_bytes`, `void_cas_gc_blobs`) and logged per project.
