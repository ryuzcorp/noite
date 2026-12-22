# syntax=docker/dockerfile:1
# THE Noite image (SPEC, Image): `ghcr.io/<owner>/noite`, the whole
# install in one container. The runner is PID 1 (under tini) and owns every
# other process:
#
#   ├── cello             tenant fleets (uid 10020)
#
# Targets:
#   noite (default)  the published image
#   dev              `make dev`: same runtime plus the Rust toolchain,
#                    cargo-watch; sources are bind-mounted.
#
# Farol runs no local control UI: no UI bake, no fleet #0. The optional
# dashboard is an external browser-direct client; first-boot admin bootstrap
# lives on the runner's local admin socket.
#
# One Cello, one Caddy, one Node, one jup, one npm, one pnpm, one bun and one
# docker CLI pin; scripts/check-versions.ts asserts they appear exactly once.
# The esbuild sidecar version lives in docker/install-sidecars.sh.
# Cello comes from ryuzcorp/cello (docs https://cello.ryuz.eu; SPEC,
# Cello), published with SLSA provenance attestations. The two
# ARG lines below are the single source of the pin: a bump changes only
# these values (the tag, then the digest from the release's publish summary).
# scripts/check-versions.ts asserts the tag format and the digest pin,
# and CI verifies the digest is what the tag resolves to plus its
# attestation. A lab build of an unpublished tip overrides CELLO_IMAGE
# with a local image.
ARG CELLO_VERSION=0.8.0
ARG CELLO_DIGEST=sha256:9ae206b4dae43fb2290d88ccb8b50bf333afefe321b47470ffa9d113a75ff061
ARG CELLO_IMAGE=ghcr.io/ryuzcorp/cello:${CELLO_VERSION}@${CELLO_DIGEST}
# Noite's own release version, reported by the instance heartbeat
# (`NOITE_BUILD_VERSION` ENV in the runtime stages): the tag without `v` on a
# release build (images.yml passes it), `dev` otherwise.
ARG NOITE_BUILD_VERSION=dev
ARG CADDY_VERSION=2.11.9
# The edge route-table module (apps/edge/, handler `http.handlers.edge_routes`):
# a local path, so no version pin — but its go.mod must require exactly
# CADDY_VERSION above (scripts/check-versions.ts asserts it), or Go's
# minimum version selection would silently raise the Caddy xcaddy builds.
# The builder image is digest-pinned like every other FROM below: the
# multi-arch index digest comes from
# `docker buildx imagetools inspect --format '{{.Manifest.Digest}}'`.
ARG CADDY_DIGEST=sha256:409a9e515de42fb07fda78ac23b0c37f75d6a039858c399cad3de5c1c97eeeeb
ARG NODE_VERSION=24.22.3
# The Node tarballs' sha256, per arch, from the release's signed
# SHASUMS256.txt (nodejs.org/download/release/v${NODE_VERSION}/); the install
# below verifies the download before it unpacks it.
ARG NODE_SHA256_X64=4f2b175a6d53a5c617a80dba2676238a0688cef28c6da4eba35c7d844e66fcfb
ARG NODE_SHA256_ARM64=6e51a2ada00f0011cc266f65d98922b403d7ad88f809ca2aa615a5fe1ce6e86c
ARG NODE_DIGEST=sha256:873f586f3794f52281bd039bf02c048a0be08fde619338f9941bad1eb6b34530
# The build and dev toolchains, tag plus index digest. `RUST_VERSION` is a
# major pin (`rust:1-bookworm`), `BUN_VERSION` a minor one (`1.4-debian` and
# `1.4-slim` share it but not their digest). Keep the tags for readability.
ARG RUST_VERSION=1
ARG RUST_DIGEST=sha256:06c6f058ead65e977c85a8efe6896e543d0785db44c185831733b58ec74084cd
ARG BUN_VERSION=1.4
ARG BUN_DEBIAN_DIGEST=sha256:3dddea58e1f8f2240eca906b023fedb944f9a8352515a35309fd0c879fe00aaa
ARG BUN_SLIM_DIGEST=sha256:b780593f3e10918cbdaec3d5a08d52224b9198069a65eb47812085c2ec007643
# jup (https://github.com/unjs/jup) runs the tenant's npm, pnpm or Yarn at
# the version the project pins. The npm tarball's sha512, as hex.
ARG JUP_VERSION=0.6.6
ARG JUP_SHA512=50dd68efc2658649363b58a3e9d4ade2d9df6228ef712c5136ce0286f909772f3fcd5ccbfdf0f844612271e943561e26f06e4db200597723c3108cff3931ca3a
# npm and pnpm bundled for unpinned tenant projects (SPEC, Package managers):
# exact releases, with the registry tarballs' sha512 as hex. Bumping is an
# image release: the runner's BUNDLED_*_VERSION consts must name the same
# releases (scripts/check-versions.ts asserts it).
ARG NPM_VERSION=12.2.2
ARG NPM_SHA512=2a09606d9c9a71fee31fe147b8d46a56e0b3422f15848d9aec9f3b231e3716c3d3b99a065a62175c6759b4150e03bf6fc0bf8825112a511573ba903b3ec41370
ARG PNPM_VERSION=12.18.0
ARG PNPM_SHA512=9d7882d5dc82147ecfc4e062aa34834e0ad0296710a1837a1115ae012127d36b7109e321ac1598a1dd0a65597681b1e99917e12ed0d749eae91187943363beb3
# cloudflared: the Cloudflare Tunnel client the runner supervises when
# `NOITE_INGRESS=tunnel`. Pinned release from
# github.com/cloudflare/cloudflared releases, per-arch sha256 of the
# `cloudflared-linux-<arch>` binaries, verified before install below
# (scripts/check-pins.ts owns the rule). The tag carries no `v` prefix.
ARG CLOUDFLARED_VERSION=2026.12.0
ARG CLOUDFLARED_SHA256_AMD64=55a73f40dfac9bee4a3bde83d8e8ff9364ba35816c4921adca949dc4fb9ba3ef
ARG CLOUDFLARED_SHA256_ARM64=113022beb797eb4bb1fa4a32f451aac7ea013dbfad1a55ee22b59c424bf2d373
# docker CLI: Cello drives tenant Sandbox containers through the host's
# engine (`cello deploy` pulls images, the fence installs its nftables
# rules), so the image needs the CLI and the compose file mounts the host
# socket. Pinned against the signed apt repo (scripts/check-versions.ts
# asserts it); the revision carries the base's Debian release, so a base
# move needs a repin.
ARG DOCKER_VERSION=5:29.9.3-1~debian.13~trixie

FROM ${CELLO_IMAGE} AS cello

 # --- Caddy with the edge route-table module ----------------------------------
 # Built on the build host's platform and cross-compiled for the target, so an
 # arm64 image does not run the Go toolchain under emulation.
 # The builder image's own CADDY_VERSION env (v-prefixed, from the tag above)
 # is the version xcaddy builds.
FROM --platform=$BUILDPLATFORM docker.io/library/caddy:${CADDY_VERSION}-builder@${CADDY_DIGEST} AS caddy-build
 ARG TARGETOS
 ARG TARGETARCH
 # The builder image is golang-based, so the module's own tests run here and
 # the image job covers them (`go vet`, formatting, `go test -race`). The
 # race detector needs a C compiler the builder image does not carry.
 COPY apps/edge /edge
 RUN apk add --no-cache gcc musl-dev \
     && cd /edge && go vet ./... && test -z "$(gofmt -l .)" && CGO_ENABLED=1 go test -race ./...
RUN GOOS="${TARGETOS}" GOARCH="${TARGETARCH}" CGO_ENABLED=0 xcaddy build \
      --with "github.com/ryuzcorp/noite/edge=/edge" \
      --output /out/caddy

# --- runner binary ----------------------------------------------------------
FROM docker.io/library/rust:${RUST_VERSION}-bookworm@${RUST_DIGEST} AS runner-build
WORKDIR /src
# mold: the release link is minutes under GNU ld (measured 168s vs 102s for
# one-crate-relink locally); pinned 3.0.0 tarball per arch with checked SHA,
# same pin Cello CI uses. Builder-stage only: never reaches the image.
ARG TARGETARCH
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev curl \
  && rm -rf /var/lib/apt/lists/* \
  && case "$TARGETARCH" in \
       amd64) mold_pkg=x86_64; mold_sha=6c90d4a474c7c0409dfb575be03a5345878ac14fdba18de8b40fa58c60121189 ;; \
       arm64) mold_pkg=aarch64; mold_sha=52c759d3689babaea4c42af2f31062a74ab83e17ffb5a8090232534c67b70577 ;; \
       *) echo "unsupported arch $TARGETARCH for mold" >&2; exit 1 ;; \
     esac \
  && curl -fsSL -o /tmp/mold.tgz "https://github.com/rui314/mold/releases/download/v3.0.0/mold-3.0.0-${mold_pkg}-linux.tar.gz" \
  && echo "${mold_sha}  /tmp/mold.tgz" | sha256sum -c - \
  && tar -xzf /tmp/mold.tgz -C /tmp "mold-3.0.0-${mold_pkg}-linux/bin/mold" "mold-3.0.0-${mold_pkg}-linux/bin/ld.mold" \
  && install -m 755 "/tmp/mold-3.0.0-${mold_pkg}-linux/bin/mold" "/tmp/mold-3.0.0-${mold_pkg}-linux/bin/ld.mold" /usr/local/bin/ \
  && rm -rf /tmp/mold.tgz "/tmp/mold-3.0.0-${mold_pkg}-linux" \
  && mold --version
ENV RUSTFLAGS="-C link-arg=-fuse-ld=mold"
COPY apps/runner/Cargo.toml apps/runner/Cargo.lock ./
COPY apps/runner/src ./src
# The schemas are `include_str!`-embedded: needed to build, never shipped.
COPY apps/runner/schema*.sql ./
# The Void proxy worker is `include_str!`-embedded the same way:
# `src/void/void_proxy.rs` includes `../../../void-proxy/...`, which is
# `/void-proxy/...` from this stage's `/src` crate root. Only the shipped
# tree (worker.ts + src/): tests never enter the build.
COPY apps/void-proxy/worker.ts /void-proxy/worker.ts
COPY apps/void-proxy/src /void-proxy/src
# Cache mounts keep the crate registry and target/ between builds, so a source
# change recompiles the runner crate only, not every dependency. They never
# reach the image: the binary is copied out of the mount, and `--locked`
# still builds exactly what Cargo.lock pins.
RUN --mount=type=cache,id=noite-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=noite-cargo-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=noite-runner-target,target=/src/target,sharing=locked \
    cargo build --release --locked \
  && install -D -m 0755 target/release/noite-runner /out/noite-runner \
  && strip /out/noite-runner

# --- Void sandbox controller bundle -----------------------------------------
# Fixed bundle for the `noite-void-sandbox` script (SPEC, Void sandbox
# controller): the Noite-owned runtime in apps/void-sandbox over the pinned
# `void` npm version. Installs from the package's own lockfile
# (`bun install --frozen-lockfile`, same as ui-build) and compiles
# `dist/worker.js` + `dist/meta.json`. Only dist/ leaves this stage (copied
# into `noite` below); the runner deploys it as `noite-void-sandbox` (a later
# change renders the config).
FROM docker.io/oven/bun:${BUN_VERSION}-slim@${BUN_SLIM_DIGEST} AS void-sandbox-build
WORKDIR /app
COPY apps/void-sandbox/package.json apps/void-sandbox/bun.lock ./
RUN --mount=type=cache,id=noite-bun-cache,target=/root/.bun/install/cache,sharing=locked \
    bun install --frozen-lockfile
COPY apps/void-sandbox/ ./
RUN bun run build && test -s dist/worker.js && test -s dist/meta.json

 # --- runtime shared by `noite` and `dev` -----------------------------------
 # Runtime base is the slim variant (T6.3): ui-build stays on full debian
 # (build tools); the runtime only needs bun + apt-installed bins.
FROM docker.io/oven/bun:${BUN_VERSION}-slim@${BUN_SLIM_DIGEST} AS base
LABEL org.opencontainers.image.licenses="Apache-2.0"
ARG TARGETARCH
ARG NODE_VERSION
ARG NODE_SHA256_X64
ARG NODE_SHA256_ARM64
ARG JUP_VERSION
ARG JUP_SHA512
ARG NPM_VERSION
ARG NPM_SHA512
ARG PNPM_VERSION
ARG PNPM_SHA512
# Re-declared so they can be read after FROM: the global defaults (or the
# --build-arg values) are what the ENV block below bakes in.
ARG CELLO_VERSION
ARG NOITE_BUILD_VERSION
ARG DOCKER_VERSION
ARG CLOUDFLARED_VERSION
ARG CLOUDFLARED_SHA256_AMD64
ARG CLOUDFLARED_SHA256_ARM64
# bun: tenant `bun install` / builds. node: real Node (not bun's shim) for
# tenant steps that need it, e.g. loading `cloudflare.config.ts` (the `cf`
# CLI config needs Node's module hooks); only the binary, no npm. jup:
# npm, pnpm and Yarn for tenants that use them: Yarn downloads per app, but
# npm and pnpm ship in `/opt/jup-bundled` at the pinned releases and the
# runner seeds each app's JUP_HOME from it, so unpinned projects never touch
# the registry for the manager itself (SPEC, Package managers); plain JS on
# that Node.
# nftables: the tenant egress policy (SPEC, Egress policy). apparmor:
# `apparmor_parser` for Cello's fence installer, which loads the
# `cello-default` profile on Podman hosts with AppArmor enforced.
# git: the Git smart-HTTP adapter and deploy worktrees. S3 goes through the
# runner's native client (no awscli, no Python).
# coreutils: the runner deletes tenant trees with `rm -rf --one-file-system`
# (Debian rm 9.x, essential in this base — pinned here so it cannot vanish).
COPY docker/install-sidecars.sh /tmp/install-sidecars.sh
RUN apt-get update && apt-get install -y --no-install-recommends \
      tini ca-certificates coreutils curl git nftables apparmor iptables unzip xz-utils gnupg \
  && install -m 0755 -d /etc/apt/keyrings \
  && curl -fsSL https://download.docker.com/linux/debian/gpg -o /etc/apt/keyrings/docker.asc \
  && chmod a+r /etc/apt/keyrings/docker.asc \
  && echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/debian $(. /etc/os-release && echo "$VERSION_CODENAME") stable" > /etc/apt/sources.list.d/docker.list \
  && apt-get update && apt-get install -y --no-install-recommends docker-ce-cli=${DOCKER_VERSION} \
  && docker --version \
  && rm -rf /var/lib/apt/lists/* \
  && sh /tmp/install-sidecars.sh && rm /tmp/install-sidecars.sh \
  && arch="$(dpkg --print-architecture)" \
  && case "${arch}" in \
       amd64) NODE_PKG=linux-x64; NODE_SHA256="${NODE_SHA256_X64}" ;; \
       arm64) NODE_PKG=linux-arm64; NODE_SHA256="${NODE_SHA256_ARM64}" ;; \
       *) echo "unsupported arch: ${arch}" >&2; exit 1 ;; \
     esac \
  && curl -fsSL -o /tmp/node.tar.xz "https://nodejs.org/download/release/v${NODE_VERSION}/node-v${NODE_VERSION}-${NODE_PKG}.tar.xz" \
  && echo "${NODE_SHA256}  /tmp/node.tar.xz" | sha256sum -c - \
  && tar -xJ --no-same-owner -f /tmp/node.tar.xz -C /usr/local --strip-components=1 "node-v${NODE_VERSION}-${NODE_PKG}/bin/node" \
  && rm /tmp/node.tar.xz \
  && [ "$(node --version)" = "v${NODE_VERSION}" ] \
  && curl -fsSL -o /tmp/jup.tgz "https://registry.npmjs.org/jup/-/jup-${JUP_VERSION}.tgz" \
  && echo "${JUP_SHA512}  /tmp/jup.tgz" | sha512sum -c - \
  && mkdir -p /opt/jup && tar -xzf /tmp/jup.tgz --no-same-owner -C /opt/jup --strip-components=1 \
  && rm /tmp/jup.tgz \
  && ln -s /opt/jup/bin/jup.mjs /usr/local/bin/jup \
  && jup --version \
  && JUP_HOME=/tmp/jup-home jup enable --install-directory /usr/local/bin npm pnpm yarn \
  && rm -rf /tmp/jup-home \
  && curl -fsSL -o /tmp/npm.tgz "https://registry.npmjs.org/npm/-/npm-${NPM_VERSION}.tgz" \
  && echo "${NPM_SHA512}  /tmp/npm.tgz" | sha512sum -c - \
  && curl -fsSL -o /tmp/pnpm.tgz "https://registry.npmjs.org/pnpm/-/pnpm-${PNPM_VERSION}.tgz" \
  && echo "${PNPM_SHA512}  /tmp/pnpm.tgz" | sha512sum -c - \
  && rm /tmp/npm.tgz /tmp/pnpm.tgz \
  && JUP_HOME=/opt/jup-bundled jup cache install -g --cache-only "npm@${NPM_VERSION}" "pnpm@${PNPM_VERSION}" \
  && case "${TARGETARCH}" in \
       amd64) CLOUDFLARED_SHA256="${CLOUDFLARED_SHA256_AMD64}" ;; \
       arm64) CLOUDFLARED_SHA256="${CLOUDFLARED_SHA256_ARM64}" ;; \
       *) echo "unsupported arch: ${TARGETARCH}" >&2; exit 1 ;; \
     esac \
  && curl -fsSL -o /tmp/cloudflared "https://github.com/cloudflare/cloudflared/releases/download/${CLOUDFLARED_VERSION}/cloudflared-linux-${TARGETARCH}" \
  && echo "${CLOUDFLARED_SHA256}  /tmp/cloudflared" | sha256sum -c - \
  && install -m 755 /tmp/cloudflared /usr/local/bin/cloudflared \
  && rm /tmp/cloudflared \
  && cloudflared --version \
  && rm --version | head -1 \
  && rm --help | grep -q -- --one-file-system \
  && chmod -R a+rX /opt/jup-bundled
# The bundled-manager guarantee, checked at build time: a fresh JUP_HOME
# seeded the way the runner seeds each app, with every network path dead,
# runs the bundled releases. If jup ever lays out its store differently or
# needs the registry for an installed exact version, the build fails here.
RUN set -eu; \
    mkdir -p /tmp/bundled-check/work; \
    printf '{"name":"check"}\n' > /tmp/bundled-check/work/package.json; \
    for spec in "pnpm:${PNPM_VERSION}" "npm:${NPM_VERSION}"; do \
      name="${spec%%:*}"; version="${spec##*:}"; \
      printf '{"devEngines":{"packageManager":{"name":"%s","version":"%s"}}}\n' "$name" "$version" > "/tmp/bundled-check/spec-$name.json"; \
      rm -rf "/tmp/bundled-check/home-$name"; \
      mkdir -p "/tmp/bundled-check/home-$name/jup/v1/$name"; \
      cp -r "/opt/jup-bundled/v1/$name/$version" "/tmp/bundled-check/home-$name/jup/v1/$name/"; \
      (cd /tmp/bundled-check/work && \
        HOME="/tmp/bundled-check/home-$name" JUP_HOME="/tmp/bundled-check/home-$name/jup" \
        JUP_SPEC_FILE="/tmp/bundled-check/spec-$name.json" \
        JUP_ENABLE_AUTO_PIN=0 JUP_QUIET_ADVISORIES=1 \
        HTTPS_PROXY=http://127.0.0.1:9 HTTP_PROXY=http://127.0.0.1:9 \
        ALL_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 http_proxy=http://127.0.0.1:9 \
        "$name" --version | grep -qx "$version"); \
    done; \
    rm -rf /tmp/bundled-check
# Sandbox users (SPEC, Tenant isolation): tenant fleets run as `fleet`; each
# app's builds and release commands run as their own uid from the reserved
# per-app range (RUNNER_BUILD_UID_BASE=10030, RUNNER_BUILD_UID_RANGE=1024 in
# apps/runner/src/config.rs), which the nft policy closes off as one range;
# the platform source node runs as its own dedicated uid (PLATFORM_UID=10025
# in apps/runner/src/config.rs), outside every tenant range, so a sandbox
# escape to a tenant uid can never read its state dir.
# The runner assigns those uids numerically — setuid/setgid needs no passwd
# entry — but the range is pre-created here because Node's os.userInfo()
# throws for a uid with no /etc/passwd entry, which would break npm/pnpm/Yarn
# and any Node-based tenant step. Keep the range in step with config.rs.
RUN useradd -u 10020 -m -s /bin/sh fleet \
  && echo "platform:x:10025:10025::/data/runner:/bin/sh" >> /etc/passwd \
  && echo "platform:x:10025:" >> /etc/group \
  && for uid in $(seq 10030 11053); do \
       echo "noite-build-${uid}:x:${uid}:${uid}::/data/runner:/bin/sh" >> /etc/passwd; \
       echo "noite-build-${uid}:x:${uid}:" >> /etc/group; \
     done \
  && mkdir -p /data
COPY --from=cello /usr/local/bin/cello /usr/local/bin/cello
COPY --from=caddy-build /out/caddy /usr/local/bin/caddy
RUN caddy version && caddy list-modules | grep -qx 'http.handlers.edge_routes'
# Apache-2.0 §4(a): a distributed image carries a copy of the License, and
# §4(d) its NOTICE (third-party attributions, e.g. the bundled editor).
COPY LICENSE NOTICE /licenses/
WORKDIR /data
# Everything the edge proxies to lives in this container (tenant fleets
# and the runner API on 127.0.0.1:8080); the runner hardcodes those
# upstreams. These are the paths it reads and writes.
ENV RUNNER_BIND=0.0.0.0:8080 \
    PATH="/usr/local/bin:${PATH}" \
    CELLO_ESBUILD=/usr/local/bin/esbuild \
    NOITE_BUILD_VERSION="${NOITE_BUILD_VERSION}" \
    CELLO_VERSION="${CELLO_VERSION}" \
    NOITE_DB=/data/noite.sqlite \
    RUNNER_WORK_DIR=/data/runner \
    CADDYFILE_PATH=/data/caddy/Caddyfile \
    CADDY_ROUTES_PATH=/data/caddy/routes.json \
    CADDY_ACCESS_LOG=/data/caddy/access.log \
    CADDY_ADMIN_URL=http://127.0.0.1:2019 \
    NOITE_FLEET_PORTS=20000-29999
VOLUME /data
EXPOSE 80 443

# --- dev --------------------------------------------------------------------
FROM base AS dev
# The Rust toolchain + cargo-watch for the runner. No baked runner or
# bundle: the sources are bind-mounted (docker/compose.dev.yaml).
# rustup's bootstrap binary from its own archive, with the sha256 rustup
# publishes next to it (`…/archive/<version>/<target>/rustup-init.sha256`).
# The dev target only, but a `curl | sh` installer is still an unverified
# download.
ARG RUSTUP_VERSION=1.29.3
ARG RUSTUP_SHA256_X64=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
ARG RUSTUP_SHA256_ARM64=9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282
RUN apt-get update && apt-get install -y --no-install-recommends \
      pkg-config libssl-dev gcc libc6-dev inotify-tools \
  && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH="/usr/local/cargo/bin:/usr/local/bin:${PATH}" \
    CARGO_TERM_COLOR=always
RUN set -eu; \
    case "$(dpkg --print-architecture)" in \
      amd64) RUSTUP_TARGET=x86_64; RUSTUP_SHA256="${RUSTUP_SHA256_X64}" ;; \
      arm64) RUSTUP_TARGET=aarch64; RUSTUP_SHA256="${RUSTUP_SHA256_ARM64}" ;; \
      *) echo "unsupported arch: $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    curl -fsSL -o /tmp/rustup-init "https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/${RUSTUP_TARGET}-unknown-linux-gnu/rustup-init"; \
    echo "${RUSTUP_SHA256}  /tmp/rustup-init" | sha256sum -c -; \
    chmod +x /tmp/rustup-init; \
    /tmp/rustup-init -y --profile minimal --no-modify-path; \
    rm /tmp/rustup-init; \
    cargo install cargo-watch --locked
# Farol runs no local control UI: the runner serves the public API
# directly, so no bundle directory is configured at all.
ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["/bin/sh", "/opt/noite/dev.sh"]

# --- the published image (default target: last stage) ----------------------
FROM base AS noite
# glibc creates one malloc arena per thread by default (8 x cores on x86_64);
# multi-threaded spawn/stop churn then holds many 64 MiB arenas in virtual and
# resident memory. Two arenas keep small boxes bounded without serializing
# allocation.
ENV MALLOC_ARENA_MAX=2
COPY --from=runner-build /out/noite-runner /usr/local/bin/noite-runner
# Fixed Void sandbox controller bundle + meta (SPEC, Void sandbox
# controller), deployed by the runner as `noite-void-sandbox`.
COPY --from=void-sandbox-build /app/dist /opt/noite/void-sandbox
ENTRYPOINT ["/usr/bin/tini", "--", "noite-runner"]
