### Added

- Domain rows now carry their authoritative DNS targets: `challengeName` (the exact `_noite-challenge.<hostname>` TXT name verification looks up) on every row, and `cnameTarget` when the instance sets `NOITE_CF_FALLBACK_HOST`. `project:read` holders see the targets but never the pending claim's verification token, which still rides only to `instance:domains` managers.

### Changed

- `GET /v2/projects/{id}/domains` now also admits `instance:domains` (previously `project:read` only), so the service plane can read a project's domain claims back with the same scope it manages them under. Settings reads are unchanged.

### Operator action required

- Optional: set `NOITE_CF_FALLBACK_HOST` (a DNS hostname, e.g. the Cloudflare for SaaS fallback origin) to expose `cnameTarget` on domain rows. Unset stays absent — no target is derived from any other setting. An invalid value refuses the boot.
