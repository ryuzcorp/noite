### Fixed

- Private-preview sign-in lands back on the flat preview host (`<slug-prefix>-p-<hash8>.<base>`) when that is where the visitor was gated, instead of bouncing to the legacy two-level host that Cloudflare Universal SSL does not cover. The control UI rebuilds both hosts from the runner's own environment row and uses the `return` host only to select between them, so a forged `return` still lands on the legacy host, never off the environment.
