### Added

- Cello workload identity: successful OIDC deploys record the issuer pair and worker subject the fleet serves (runner-assigned account id, issuers read back from the fleet loopback, status-gated stamp). The project Overview tab shows the identity with copy-ready AWS/GCP/Anthropic/OpenAI trust snippets, and the Instance trust page manages per-project workload policies.
- Token exchange accepts Cello worker JWTs (ES256/RS256): exact recorded issuer and subject, runner API origin audience, single-use `jti`, grant capped at `min(token remaining, 1 hour)` on the project's policy. New operator routes `POST/GET /api/v1/workload-trust` and `DELETE /api/v1/workload-trust/{id}`.

### Operator action required

- Workload exchange refuses until a workload policy is registered per project (Instance trust page or `POST /api/v1/workload-trust`); preview-environment tokens never match by design.
