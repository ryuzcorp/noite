### Added

- Service-plane project create (`POST /v2/projects`) accepts an optional initial policy: `limits` (the exact `PUT .../limits` body) and `state` (`active | sleeping | held | suspended | expired`). Each explicit field needs the same scope as its separate mutation — `instance:limits` or `instance:state` — so create never widens authority; omitting both creates the platform defaults. Values are validated before the project row lands. The requested state and its consistent desired intent commit in the same transaction as the app row (`held`, `suspended`, `expired` persist `desired_state=stopped`; `active` and `sleeping` persist `running`); initial limits use the same service as `PUT .../limits`.
- The create receipt's body hash covers the normalized initial policy: an explicit default (`limits: {}`, `state: "active"`) replays a policy-less request, a changed limit or state on the same key is the existing 409 `idempotency_key_mismatch`, and a replay never re-applies the policy over later `PUT .../limits` or `PUT .../state` writes.
- Create is now crash- and disconnect-safe from end to end: the whole mutation (receipt resolution, app creation, labels, policy, receipt) runs as owned detached work, and a new `project_create_pending` row commits in the same transaction as the app row. A caller that times out or disconnects, or a process that dies before the receipt, no longer strands a project: a same-key retry finishes that exact project (labels and policy included) and never adopts another key's slug. The in-flight row goes away when the receipt lands or the app row is deleted.

### Operator action required

- `PUT /v2/projects/{id}/state` with `active` changes only the edge state. It does not start a project whose create persisted `desired_state=stopped`; restore `desiredState: running` through `PATCH /v2/projects/{id}/settings` when the project should run again.
- A project created before this change, or an old pending create replayed after an upgrade, may truthfully report `active`/`running`. Read the create response and current state; do not treat the requested state as an atomic held proof or adopt such a project into a migration embargo claim.

### Fixed

- A limits write commits the app limit, edge policy, and retention rows in one transaction: a failure halfway can no longer leave a project with part of its policy applied.
