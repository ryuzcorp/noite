### Changed

- The Node `@noitenow/cli` is merged into the single Rust `noite` binary: host lifecycle commands plus `deploy`, `project`, `sandbox`, `replay`, `fixture`, `ci`, `doctor --project`, `init`, `admin` and `grant` ship in one static binary (Linux and macOS, amd64 and arm64).
- `curl https://noite.now/run.sh | bash -s install` now installs only the `noite` binary; run `noite up` on the server to provision and start Noite.
- Release tags publish the `noite` CLI tarballs for Linux and macOS instead of publishing `@noitenow/cli` to npm.
