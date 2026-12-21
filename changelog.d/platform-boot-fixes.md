### Fixed

- The platform source node state dir is handed to the fleet uid it runs as (with its private `tmp/` scratch dir) instead of staying root-owned: a fresh install's node no longer crash-loops on `read NAME_MAX for <work>/source-platform` with `/ready` failing and every API call answering 503.
- The platform webhook and proxy token rows are owned by the platform (`app_id = 'platform'`), so the boot orphan pass no longer drops and re-mints them under the just-spawned node: push webhooks verify (deploys start at once instead of waiting for the tip sweep) and the deployed platform proxy token matches the runner's.
- The boot orphan pass now runs before the platform plane mints its sealed rows, so an upgrade from a build with app-owned platform rows converges on one shared secret in a single boot.
