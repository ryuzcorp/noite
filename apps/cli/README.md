# `noite` — Noite CLI

Single static Rust binary for operating a self-hosted **Noite** instance and driving its runner API: host lifecycle (`up`, `down`, `start`, `stop`, `restart`, `update`, `status`, `doctor`, `backup`, `restore`, `logs`, `usage`, `uninstall`), prebuilt-dist deploys (`deploy`), runner commands (`project`, `sandbox`, `replay`, `fixture`, `ci`, `doctor --project`) and server-local administration (`init`, `admin`, `grant`).

Void-compatible app workflows stay in the stock [Void CLI](https://void.cloud/reference/cli): `noite` refuses `connect`, `db`, `github`, `secrets`, `env` and the rest of the Void-owned surface with a pointer to `void <command>`. Noite implements Void's platform API, so `void connect https://api.<domain>` and `void deploy` work against an instance.

## Install

Each `v*` release attaches static `noite` tarballs for Linux and macOS (amd64 and arm64), combined `SHA256SUMS`, and GitHub build-provenance attestations.

```sh
curl -fsSL https://noite.now/run.sh | bash -s install
```

This installs only the `noite` binary (`/usr/local/bin` as root, else `~/.local/bin`; override with `NOITE_BIN_DIR`, pin with `--version <tag>`).

Or install with [mise](https://mise.jdx.dev/):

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

mise selects `noite-<version>-<os>-<arch>.tar.gz`, checks it against the release's `SHA256SUMS`, and on public GitHub checks its GitHub artifact attestation. Without mise, you can verify a downloaded tarball by hand:

```sh
sha256sum -c SHA256SUMS
gh attestation verify noite-<version>-linux-amd64.tar.gz --repo ryuzcorp/noite
```

Without the installer or mise, build from the checkout:

```sh
cargo build --manifest-path apps/cli/Cargo.toml --release
```

## Usage

```sh
# On a fresh Linux server (root/sudo): provision and start Noite.
sudo noite up --domain app.example.com

# Stop serving (data and .env are preserved) and start again.
sudo noite down
sudo noite up

# Upgrade within the release lineage (or pin the newest pre-release).
sudo noite update
sudo noite update --pre

# Host health, status, backups, logs.
noite status
noite doctor
noite logs -f
```

`noite up` on a fresh host runs the setup installer (Docker/Podman plus the pinned Noite image, bundled RustFS or external S3, Caddy on 80/443, generated `.env`); on an existing install it starts the stack and waits for readiness. `NOITE_DOMAIN`, `NOITE_ENGINE`, `NOITE_TENANCY`, `NOITE_TELEMETRY`, `NOITE_SWAP` and the other installer settings pass through.

### App deploys and runner API

`noite deploy` pushes a prebuilt `dist/` plus `wrangler.jsonc` as a fast-forward commit over Git smart-HTTP (no server build), with GitHub Actions outputs and PR comments. It needs `git` on the machine.

```sh
noite deploy --slug <slug> --url https://git.<domain> --token $NOITE_API_KEY
```

Runner API commands take `--runner-url` or `NOITE_RUNNER_URL`, and the grant bearer from `NOITE_GRANT` only (never a flag; plain `http` is allowed only for loopback):

```sh
export NOITE_RUNNER_URL=https://api.<domain> NOITE_GRANT=<grant>
noite project list
noite project deploy --project <id> --sha <sha>
noite project rollback <sha> <project>
noite sandbox open --project <id> --sha <sha> --image <name>@sha256:<64 hex>
noite replay run <base> <head> --project <id> --scenario-file noite.replay.yaml
noite ci run --project <id> --sha <sha>
noite doctor --project <id>
```

Server-local admin commands (`init`, `admin`, `grant`) talk to the runner over the local Unix admin socket; on a managed install they run through `compose exec` automatically:

```sh
sudo noite init --display operator
noite admin recover --principal <id>
noite grant create --principal <id> --scope project:deploy --project <id>
```

Full reference: <https://noite.now/reference/cli>.
