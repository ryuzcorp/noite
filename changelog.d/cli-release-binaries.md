### Added

- Release tags publish static Linux `noite` host CLI tarballs (amd64 and arm64) with `SHA256SUMS` and GitHub build-provenance attestations, installable with `mise use -g 'github:ryuzcorp/noite[prerelease=true]'` (drop `prerelease` after a stable release).
- `noite --version` reports the release tag version (for example `0.3.0-beta.N`) instead of the crate's base `0.3.0` version.
