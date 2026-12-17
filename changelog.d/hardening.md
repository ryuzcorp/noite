### Fixed

- Outbound email rejects a MIME `From` header whose display phrase itself reads as an address (`someone@example.com <sender>`), matching the Void proxy's single-mailbox check, and accepts idempotency keys with spaces while answering invalid keys with `INVALID_TO`.
- Void CLI asset and Worker module uploads stream to the CAS scratch file while hashing and enforcing the declared size, SHA-256 and MD5, instead of buffering the whole request body in memory.
- A runner restart mid-deploy after D1 migrations but before activation now closes the interrupted target attempt and its linked deploy row as failed, marks the app failed, emits the Void deploy stream's terminal error event, and makes the deploy retryable; a retry of the same deploy tree skips re-running migrations. Boot recovery is idempotent if the runner crashes between the orphan sweep and that cleanup.
