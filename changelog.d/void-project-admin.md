### Added

- Stock `void` 1.15 custom-domain commands (`void domain add`, `list`, `status`, `delete`) now use Noite's custom-domain service: hostnames map to their TXT ownership challenge and live status, scoped to the project (`project:read` for reads, `project:deploy` for mutations), and audited.
- A normal browser-login grant (instance-scoped with `project:deploy`) can now delete its own Void-created project with `void project delete`; project-scoped tokens, read-only grants and git-sourced projects remain refused.

### Changed

- `void flags set` now returns a structured 501 `flagship` capability refusal instead of a raw 404.
