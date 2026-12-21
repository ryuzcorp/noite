### Changed

- Instance mail no longer needs the shared project-mail domain: `NOITE_SMTP_HOST` plus `NOITE_INSTANCE_EMAIL_FROM_DOMAINS` boots with `NOITE_EMAIL_DOMAIN` empty. Tenant project mail (`sendEmail()`, destination verification, `<slug>@<domain>` senders, `__VOID_EMAIL_DOMAIN`) then stays fully off — project send routes answer not-configured exactly as with no SMTP — while `POST /api/v1/email/send` serves operator principals through the relay. The boot still refuses SMTP with neither sender domain set.

### Operator action required

- Outer-style cloud installs that must not let tenant apps send from the relay should unset `NOITE_EMAIL_DOMAIN` and set `NOITE_INSTANCE_EMAIL_FROM_DOMAINS` to the operator sender domains instead. `docker/compose.yaml` now passes `NOITE_INSTANCE_EMAIL_FROM_DOMAINS`, `NOITE_INSTANCE_EMAIL_MONTHLY_LIMIT` and `NOITE_INSTANCE_EMAIL_MINUTE_LIMIT` through (nothing pins compose env vars — only image digests are checked — so verify them when editing the file).
