### Fixed

- A migration quiesce can no longer certify while an R2 mutation it admitted
  before the fence is still writing. R2 puts (the v2 streamed upload and the
  dashboard upload) and R2 deletes now take a per-project mutation guard and
  re-read the durable fence at the backend boundary, so a request that crossed
  the fence while spooling is refused with `409 project_quiesced` without
  writing. Quiesce holds the exclusive side of that guard across the stop and
  the certification transition; an admitted mutation still completing answers
  `202` with code `fence_pending`, and the retry certifies after it drains. The
  guard belongs to the completing task, so a dropped caller no longer releases
  certification early. This proves local completion only: a timed-out upload
  or a runner restart mid-call is a hard cutover block until its remote outcome
  is conclusively resolved; a later source re-read alone does not settle it.
