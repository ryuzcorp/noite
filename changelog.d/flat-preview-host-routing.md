### Fixed

- Every preview environment publishes its flat canonical host (`<slug-prefix>-p-<hash8>.<base>`) to the edge from creation, not only once its first deploy is live: a preview URL handed out before (or between) deploys now resolves to its own environment and answers the runner's page, exactly like the legacy two-level host beside it. A flat hostname no environment owns stays unrouted (base wildcard / not-found page), and a tenant slug or verified custom domain that spells one keeps the host.
