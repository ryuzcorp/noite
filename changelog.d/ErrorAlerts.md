### Added

- Project error spike emails: the runner tracks production error occurrences per project (immediate at 100, two-minute debounce otherwise, 24-hour cooldown) and sends a digest through the operator SMTP relay from `noreply`. Recipients default to the Noite ID emails of principals holding `instance:admin`; `GET`/`PUT /api/v1/projects/{id}/alerts` reads and edits the per-project setting, which reports why it is disabled when SMTP is not configured. The console shows the setting on the project's Errors page.
