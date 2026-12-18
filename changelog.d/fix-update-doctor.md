### Fixed

- A localhost-family install now records `BASE_DOMAIN` in `.env` (and an existing `.env` without it keeps the dev default `noite.localhost`), so `noite update` and installer re-runs preserve the domain and dev ports instead of picking a public sslip.io domain.
- `doctor.sh` (and `noite update`) follows the direct-TLS HTTP-to-HTTPS redirect and probes the HTTPS edge on loopback, so `edge refuses anonymous /api/v1` no longer fails on direct-TLS installs.
