### Fixed

- `apps/dashboard/void.config.ts` carries Void's `"local"` placeholder `database_id` and `migrations_dir` on its D1 binding, so `void deploy --platform void` gets past deploy-time prerender instead of failing Miniflare schema validation before upload.
