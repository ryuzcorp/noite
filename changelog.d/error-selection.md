### Added

- Resolve, ignore or reopen up to 100 error issues in one atomic `PATCH /v2/projects/{id}/errors` request with a `project:deploy` grant. The update stays within the selected production or preview environment.
- Read every issue status together, filter server failures separately from browser issues, and see fleet 5xx totals over the trailing hour in the project errors API.
