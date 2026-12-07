### Added

- Void-platform spike (SPEC-V2 §13, post-0.3.0): the stock `void` CLI (1.13.x) can `void connect` to the runner and `void deploy --platform void`. New `apps/runner/src/api/void_platform/` serves the open contract at the CLI's own paths (discovery schema 3 with a `noite` login method, PKCE browser login approved locally with the runner credential or a paired grant, project CI tokens, projects, preflight + direct asset/Worker uploads, manifest-only finalize with SSE progress and observation pages, status/logs/rollback/cancel, secrets). Uploaded deploys become normal deployments with the new `upload` target intent: the upload is staged as a Void build tree, committed to the app's mirror, and driven through the stock pipeline (staged fleet, D1 migrate, activate, publish). Refused loudly: Workers AI, email, Browser Run, sandboxes, workflows, hyperdrive/Postgres, external databases, custom domains.

### Fixed

- Void upload integrity: asset PUTs verify raw-content size + MD5 (the CLI's `blake3` label is `BLAKE3(base64(content)+ext)`, checked at finalize where the path is known), asset CAS keys are project-scoped, leading-slash manifest paths are accepted, and superseded deployments report `live` so the CLI rollback picker offers them.
