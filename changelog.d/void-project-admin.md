### Added

- Stock `void` 1.15 custom-domain commands (`void domain add`, `list`, `status`, `delete`) now use Noite's custom-domain service: hostnames map to their TXT ownership challenge and live status, reads need `project:read` or `instance:domains`, mutations need `instance:domains`, and pending challenge tokens are shown only to callers that may manage domains.
- A normal browser-login grant (now carrying `instance:projects` and `instance:domains`, capped by the approver's grant) can delete its own Void-created project with `void project delete`; project-scoped tokens, grants without `instance:projects` and git-sourced projects remain refused.

### Changed

- `void flags set` now returns a structured 501 `flagship` capability refusal instead of a raw 404.
