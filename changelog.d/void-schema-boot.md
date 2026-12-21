### Fixed

- The runner applies every post-`schema.sql` table (void-platform, replay, sandbox, reconcile, delivery, source-import) once at boot via `db::ensure_boot_schema`, before any listener, supervisor or background task starts; request paths no longer create tables lazily. A boot failure fails the boot instead of serving with a missing table (the beta.25 first-request instance-mail failure). Test harnesses build the schema through the same boot function.
