### Added

- Console API on `/api/v1`: `GET /instance` (version, Cello and platform versions, base domain, uptime, project count, tenancy); instance members (`GET /members`, `DELETE /members/{principalId}` with self and last-admin guards); project deploy tokens (`GET|POST /projects/{id}/tokens`, `DELETE /projects/{id}/tokens/{tokenId}`, the token shown once); `POST /projects/{id}/deployments/{deploymentId}/cancel`; per-project analytics and its recording toggle, the request feed, trigger inventory (cron and queues) and KV browsing and editing (`/projects/{id}/data/kv/...`).
- Project and deployment reads now carry the console's display fields: `Project.url` (primary production URL), `Project.domains`, `Project.lastDeployment`, and per-attempt `commitMessage`, `commitAuthor`, `actor` and `finishedAt`.

### Changed

- Every `/api/v1/projects/{project_id}/...` route accepts a project id or slug; ids win on a collision, and slugs shaped like ids (UUIDs) are refused.
- Revoking an entitlement, disabling a principal or demoting an admin now also revokes that principal's OAuth refresh token families, so a refresh can no longer outlive the access it was minted from.
