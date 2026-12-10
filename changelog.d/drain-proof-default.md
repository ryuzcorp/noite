### Changed

- Migration quiesce now certifies by default. Every fleet node is spawned with Cello's `--require-drain-proof` (pinned 0.3.9), so exit `0` means a same-node Preserve stop that drained requests, quiesced durability, sealed (or never published) the bucket node log and finished the local shutdown; exit `4` and every other fate still fail closed. The `RUNNER_CELLO_DRAIN_PROOF` opt-in is gone.
- Quiesce requests that Preserve stop with `POST /shutdown?handoff=preserve` on the fleet's loopback operator API before any signal. A failed request falls back to SIGTERM, which Cello treats as a Handoff and refuses under the flag, so a signal-only stop never becomes a receipt.
- Boot probes `cello --help` for `--require-drain-proof` (the engine manifest cannot prove a CLI flag) and `/ready` answers 503 with `cello drain proof: …` when the running binary does not advertise it.
