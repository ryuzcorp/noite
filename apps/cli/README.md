# `noite` — Host Operational CLI

Zero-dependency static Rust binary for operating a self-hosted **Noite** instance.

Noite is [Void CLI](https://void.cloud/reference/cli) compatible: **`noite` owns host/instance operations only** (`start`, `stop`, `restart`, `update`, `status`, `doctor`, `backup`, `restore`, `logs`, `usage`, `uninstall`, `version`) and never duplicates app workflows (`void init`, `void connect`, `void deploy`, `void db`, `void project`, `void github`).

## Install

Each `v*` release attaches static Linux tarballs for amd64 and arm64, `SHA256SUMS`, and GitHub build-provenance attestations.

```sh
mise use -g 'github:ryuzcorp/noite[prerelease=true]'
```

While every tagged release is a pre-release, `prerelease = true` is required. After a stable `0.3.0`, omit it:

```sh
mise use -g github:ryuzcorp/noite
```

Or pin it in `mise.toml`:

```toml
[tools]
"github:ryuzcorp/noite" = { version = "latest", prerelease = true }
```

mise 2026.12.2+ ignores releases younger than 24 hours by default (`minimum_release_age`). Right after a tag, pin it: `mise use -g 'github:ryuzcorp/noite[prerelease=true]@<version>'` (or set `MISE_MINIMUM_RELEASE_AGE=0`); the unpinned command above works once the release is 24 hours old.

mise selects `noite-<version>-linux-<arch>.tar.gz`, checks it against the release's `SHA256SUMS`, and on public GitHub checks its GitHub artifact attestation. To verify a downloaded tarball by hand:

```sh
sha256sum -c SHA256SUMS
gh attestation verify noite-<version>-linux-amd64.tar.gz --repo ryuzcorp/noite
```

Without mise, build from the checkout:

```sh
cargo build --manifest-path apps/cli/Cargo.toml --release
```

## Usage

```sh
noite start --domain app.example.com
noite status
noite doctor
noite update
```
