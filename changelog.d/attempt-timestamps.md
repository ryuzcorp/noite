### Changed

- `GET /api/v1/projects/{id}/deployments` and `GET /api/v1/projects/{id}/deployments/{id}` now report `startedAt`, `finishedAt` (RFC 3339 UTC) and `durationMs` on every attempt, derived from data the pipeline already stores (the linked run's creation time, the attempt's last update): no schema change.
- The failure reason (`error`) and the pipeline stage (`status`) were already exposed and are unchanged.
