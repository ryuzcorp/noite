### Changed

- The sandbox engine proxy is now driven by a vendored Cello engine manifest instead of hand-copied bytes: every security-exact value the proxy admits (fence rulesets, AppArmor profile, bridge-create bodies, query templates) is compared against `cello-engine-manifest.json`, and every request the manifest documents maps onto an explicit route or refuses closed. The runner refuses to boot when the running Cello's `engine-manifest` output differs from the vendored file, CI re-proves the file against the pinned release, and `/ready` reports the pin under `sandbox.engineManifest`.
