### Added

- Dashboard deploys from GitHub Actions no longer need a stored token: the workflow mints a GitHub OIDC identity and exchanges it with the runner for a short-lived deploy grant. Set up a trust policy once per install (`noite-runner admin oidc-trust add ...`), scoped to repository, ref, and job workflow.
