### Added

- A GET or HEAD for a content-addressed asset missing from the active deployment now falls back to the same path in recent previous deployments of the same project and environment (Void design doc 0096). The edge retries a fleet 404 or not-found HTML shell for an asset-shaped path against the runner's internal `GET /v1/edge/asset-fallback`; the runner serves the old bytes only when the old deployment's Vite client manifest marks the file immutable and the CAS blob still matches the old manifest's hash. HTML documents and navigation requests never fall back, a failed lookup keeps the routed answer, served responses carry `X-Noite-Asset-Fallback: <deployment id>` (with old header rules and `private` cache policy on gated/non-public previews), and CAS GC pins the blobs of recent previous deployments.

### Changed

- A successful redeploy no longer makes a previously public hashed asset unreachable immediately: old content-addressed files stay reachable for up to `RUNNER_VOID_ASSET_FALLBACK_DEPLOYS` previous deployments (default 3, maximum 50) of the same target and within `RUNNER_VOID_ASSET_FALLBACK_WINDOW_S` (default 7 days). Set `RUNNER_VOID_ASSET_FALLBACK_DEPLOYS=0` to disable fallback and revoke old chunks at the next deploy.
