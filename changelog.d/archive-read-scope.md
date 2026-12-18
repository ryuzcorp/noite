### Changed

- `POST /api/v1/projects/{id}/archives` is now authorized by `project:read` so read-only grants can export source; legacy `project:deploy` grants remain accepted during rollout.
