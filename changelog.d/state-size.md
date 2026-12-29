### Fixed

- The runner's database no longer grows without bound. Grants that expired or were revoked more than a day ago are deleted, and audit rows are kept for 90 days. Successful `usage.read` rows and successful mints of read-only project grants are kept for 7 days. Per-minute request counts are kept for 90 days.
- Copying the runner's database to the bucket no longer stalls requests.
- `/ready` runs its checks at the same time and gives the source plane two seconds to answer.
- `PATCH /api/v1/projects/{id}/labels` writes nothing, and adds no audit row, when no label changes.
