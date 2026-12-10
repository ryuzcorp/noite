### Fixed

- A lost acknowledgement, a timed-out `cello r2` child, a runner restart or
  any other ambiguous R2 outcome can no longer let a migration quiesce certify
  a source as drained. Every R2 put (the v2 streamed upload and the dashboard
  upload) and batch delete now arms a create-only `project_data_intent` row in
  one `BEGIN IMMEDIATE` transaction — after local key/content-type/credentials
  validation, immediately before the child launches — that re-reads the
  project and the fence. The row stores no key, bucket, body or credential.
  It is cleared only on a definitive positive acknowledgement (or a spawn
  failure, which proves nothing was sent); a timeout, signal, non-zero exit,
  cancellation, restart or a failed clear leaves it armed. Quiesce checks
  before touching the fleet, and its final certification is one transaction
  guarded on zero unsettled rows, so it answers `202` with code
  `fence_pending` and an operator-safe count instead of a certified receipt.
  Resume restores service but never clears uncertain work, and there is no
  force-clear bypass.
