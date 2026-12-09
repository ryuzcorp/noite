### Added

- Service-plane project create (`POST /v2/projects`) accepts an optional initial policy: `limits` (the exact `PUT .../limits` body) and `state` (`active | sleeping | held | suspended | expired`). Each explicit field needs the same scope as its separate mutation — `instance:limits` or `instance:state` — so create never widens authority; omitting both creates the platform defaults. Values are validated before the project row lands and applied through the same services as the separate mutations.
- The create receipt's body hash covers the normalized initial policy: an explicit default (`limits: {}`, `state: "active"`) replays a policy-less request, a changed limit or state on the same key is the existing 409 `idempotency_key_mismatch`, and a replay never re-applies the policy over later `PUT .../limits` or `PUT .../state` writes.
- Create is now crash- and disconnect-safe from end to end: the whole mutation (receipt resolution, app creation, labels, policy, receipt) runs as owned detached work, and a new `project_create_pending` row commits in the same transaction as the app row. A caller that times out or disconnects, or a process that dies before the receipt, no longer strands a project: a same-key retry finishes that exact project (labels and policy included) and never adopts another key's slug. The in-flight row goes away when the receipt lands or the app row is deleted.

### Fixed

- A limits write commits the app limit, edge policy, and retention rows in one transaction: a failure halfway can no longer leave a project with part of its policy applied.
