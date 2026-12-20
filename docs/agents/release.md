# Cutting a release

Read before tagging or publishing.

**Cutting a release:** run `bun scripts/changelog-release.ts x.y.z` (defaults the date to today; `--dry-run` prints without writing) to fold any pending `## [Unreleased]` notes and assemble `changelog.d/` fragments into `## [x.y.z] - date` in canonical order with an `### Operator action required` section, delete the fragments, and bump `apps/cli/Cargo.toml` (`[package]` version) and its `Cargo.lock` package entry to the same version (`scripts/check-versions.ts` enforces the CLI never falls behind). Tag `vx.y.z`, try it with `curl -fsSL https://noite.now/run.sh | bash -s install --version x.y.z` and `noite up --pre` (fresh) or `noite update --pre` (existing), then mark it as a release, which moves the channels. The tag's `images.yml` gate builds the multi-arch image and the static `noite` binaries (Linux amd64/arm64 musl and macOS amd64/arm64), attaches the tarballs, combined `SHA256SUMS` and GitHub build-provenance attestations to the pre-release, and publishes no npm package.

The one local run CI cannot replace is a release-image smoke test (`TAG=<short-sha> make e2e`), which belongs to cutting a release.

Bumping a baked-image pin is a deliberate change, not part of a routine release; see [pins.md](pins.md).
