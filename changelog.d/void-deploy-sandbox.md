### Added

- `void deploy` of apps that use `getSandbox` works with the stock `void` CLI: the runner accepts the CLI's `sandbox` manifest, synthesizes the sandbox container entry the CLI strips from its upload, and builds the default sandbox image from a digest-pinned recipe (Node 26.12.1 + the Cloudflare sandbox shim). Custom images must be digest-pinned. Discovery advertises `sandbox: true` only when the sandbox plane is enabled; otherwise sandbox manifests are refused with 501.
