### Operator action required

- Grant the GitHub App the `checks: write` repository permission (Repository permissions → Checks: Read and write) if you want Noite build check runs on GitHub-synced projects. Without it builds still deploy; the check-run calls are logged and ignored.

### Added

- Builds of projects bound to a GitHub repository through the GitHub App publish a `Noite build` check run on the head SHA: `in_progress` at start, then `completed` with `success`/`failure`, a summary and a link to the deployment attempt. Operator stops complete as `cancelled`, superseded builds as `neutral`; GitHub failures or timeouts never fail or delay a build, and projects whose source is not GitHub make no GitHub API call.
