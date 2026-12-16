### Added

- Void-compatible platform email: `POST /void-proxy/email/send` forwards app sends to the runner's operator SMTP relay, with verified destinations and email verification links, per-project monthly and per-minute recipient-attempt quotas, 30-day metadata logs, 30-day idempotency records, permanent project aliases and DNS TXT-verified sending domains under `/projects/{id}/email/*`. Discovery advertises `email` when SMTP is configured and manifests accept `emailProtocolVersion` for sending.

### Changed

- Operator email settings are `NOITE_SMTP_HOST`, `NOITE_SMTP_PORT`, `NOITE_SMTP_SECURITY`, `NOITE_SMTP_USERNAME`, `NOITE_SMTP_PASSWORD`, `NOITE_EMAIL_DOMAIN`, `NOITE_EMAIL_RECIPIENTS`, `NOITE_EMAIL_MONTHLY_LIMIT` and `NOITE_EMAIL_MINUTE_LIMIT`. The old `NOITE_VOID_SMTP_*` / `NOITE_VOID_EMAIL_*` names and the proxy's per-app `VOID_PROXY_SMTP_*` settings and static allowlist are removed.

### Operator action required

- Replace the previous Void proxy email variables with the `NOITE_SMTP_*` / `NOITE_EMAIL_*` settings above; setting `NOITE_SMTP_HOST` now enables email. Remove `VOID_PROXY_SMTP_USERNAME` / `VOID_PROXY_SMTP_PASSWORD` app settings; the relay credentials live only in the runner.
