### Security

- The platform source node (every project's Artifacts repos, the operator token, the push webhook secret) now runs as its own dedicated uid `10025` (image user `platform`) instead of the shared fleet uid: a sandbox escape to a tenant uid can no longer read its state dir (`0700`, re-owned on upgrade), signal its processes, or use its scoped `platform/` bucket credentials. It gets its own cgroup leaf and, in `multi`/`cloud`, a default-deny egress fence (only DNS, the object store, the runner loopback port, and the `NOITE_AI_BASE_URL` host when set).
- The platform proxy now calls back into the runner over the runner's loopback listener instead of the hairpinned public API origin (same handler and token auth); no behavior change for per-fleet proxies.
- The platform nft fence filters the AI upstream's resolved addresses (a poisoned DNS answer naming loopback, metadata, or private space never opens for the platform uid; a literal private AI host IP is honored as operator intent) and installs even when the tenant uid ranges are off.

### Operator action required

- Upgrading re-owns `<work>/source-platform` from the old fleet uid to `10025` at boot. Boots now refuse operator uid/port ranges that cover the platform identity (`RUNNER_FLEET_UID=10025`, a build range covering `10025`, authority pins on it, or source ports inside `NOITE_FLEET_PORTS`) — move those ranges before upgrading.
