#!/usr/bin/env bash
# Noite installer: a fresh Ubuntu or Debian server to a running install.
#
#   curl -fsSL https://noite.now/run.sh | bash -s install
#
# noite.now/run.sh resolves NOITE_REF to a commit and runs this file from it
# (apps/website/public/run.sh), so every run uses the current installer.
#
# Installs Docker when missing, writes /opt/noite/{compose.yaml,.env} with
# generated secrets, opens 80/443 in ufw when it is active, starts the stack
# and waits for /ready. Re-running it is the upgrade: compose.yaml and the
# image are refreshed to the channel's newest release, .env (domain, secrets)
# is kept, and any required setting it lacks gets the first-install default.
# Across the 0.2.0 beta reset there is no upgrade: an install from Noite
# 0.1.0 (alpha/beta, any `CELLD_*` in .env) is refused with reinstall steps.
#
# On a host under 4 GB the installer also creates a 1-2 GB /noite.swap
# swapfile (swappiness 10) as a safety net for a transient peak and as the
# build leaf's bounded overflow (RUNNER_BUILD_SWAP_MB): a build larger than
# the box's spare RAM can swap the difference and finish, while fleets keep
# zero swap. Skip it with NOITE_SWAP=0.
#
# Environment (all optional; `curl … | NOITE_DOMAIN=example.com bash -s install`):
#   NOITE_DOMAIN       base domain; api./git./*. must point at this host
#                      (default: asked, <public-ip>.sslip.io on Enter or without a terminal)
#   NOITE_TELEMETRY=0  turn off the anonymous daily heartbeat (on by default);
#                      also DO_NOT_TRACK=1. https://noite.now/self-hosting/telemetry
#   NOITE_UPDATE_CHECK=0  turn off the daily release check (on by default).
#                      https://noite.now/self-hosting/operations#updating
#   NOITE_VERSION      release channel or version (default: alpha; `stable`
#                      follows final releases only, a version or a short SHA
#                      holds an install in place — except a pre-reset 0.1.0
#                      pin, which the installer refuses (reinstall instead);
#                      `noite up --pre` / `noite update --pre` pins the newest
#                      release, pre-releases included)
#   NOITE_ENGINE       container engine for Sandbox containers: `docker`
#                      (default) or `podman` (rootful Podman, socket-activated,
#                      zero idle daemon). Podman installs mount the Podman
#                      socket and compose against it; `docker compose` keeps
#                      working through a `noite-podman` CLI context.
#   NOITE_REF          git ref the installer and compose.yaml come from (default: main)
#   NOITE_DIR          install directory (default: /opt/noite)
#   NOITE_YES=1        skip the upgrade confirmation (`bash -s install --yes`
#                      does the same; NOITE_CONFIRM=1 is accepted too)
#   NOITE_SWAP=0       do not create the small-host swapfile (default: on for
#                      hosts under 4 GB with no swap)
#
# An upgrade whose image differs from the running container restarts the
# runner and every tenant fleet: the installer says so and asks once (when it
# has a terminal) before it recreates anything.
#
# Nothing runs before main on the last line, so a truncated download never
# runs half an install.

set -euo pipefail

NOITE_REPO="ryuzcorp/noite"
NOITE_REF="${NOITE_REF:-main}"
NOITE_DIR="${NOITE_DIR:-/opt/noite}"
NOITE_VERSION="${NOITE_VERSION:-alpha}"
NOITE_IMAGE_REPO="ghcr.io/ryuzcorp/noite"
READY_TIMEOUT_S=600
NOITE_SWAP="${NOITE_SWAP:-1}"
MIN_MEM_MB=1900
# 1 = skip the upgrade confirmation: --yes / -y, NOITE_YES=1, or
# NOITE_CONFIRM=1 (the flag uninstall.sh uses for its own prompt).
CONFIRM_SKIP=0
if [[ "${NOITE_YES:-0}" = "1" || "${NOITE_CONFIRM:-0}" = "1" ]]; then
  CONFIRM_SKIP=1
fi

if [[ -t 1 ]]; then
  BOLD=$'\e[1m' RED=$'\e[31m' GREEN=$'\e[32m' YELLOW=$'\e[33m' RESET=$'\e[0m'
else
  BOLD="" RED="" GREEN="" YELLOW="" RESET=""
fi

step() { printf '\n%s==>%s %s%s%s\n' "$GREEN" "$RESET" "$BOLD" "$*" "$RESET"; }
info() { printf '    %s\n' "$*"; }
warn() { printf '%swarn%s %s\n' "$YELLOW" "$RESET" "$*" >&2; }
die() {
  printf '%serror%s %s\n' "$RED" "$RESET" "$*" >&2
  exit 1
}

have() { command -v "$1" >/dev/null 2>&1; }

# stdin is this script under `curl | bash`, so questions go to /dev/tty. Only
# the terminal's foreground process group may read it: a background process
# (what `curl | sudo bash` makes of the script) is stopped by SIGTTIN for good.
can_ask() {
  (: </dev/tty) 2>/dev/null || return 1
  local stat pgrp tpgid
  stat=$(</proc/$$/stat)
  read -r _ _ pgrp _ _ tpgid _ <<<"${stat##*) }"
  [[ "$pgrp" == "$tpgid" ]]
}

check_system() {
  step "Checking the system"
  info "installer ${NOITE_REF:0:12}"
  [[ "$(id -u)" -eq 0 ]] || die "run as root: curl -fsSL https://noite.now/run.sh | bash -s install"
  [[ "$(uname -s)" == "Linux" ]] || die "Noite installs on Linux only"
  case "$(uname -m)" in
    x86_64 | amd64 | aarch64 | arm64) ;;
    *) die "unsupported architecture $(uname -m): the image is built for amd64 and arm64" ;;
  esac

  local mem_mb
  mem_mb=$(awk '/MemTotal/ { print int($2 / 1024) }' /proc/meminfo)
  ((mem_mb >= MIN_MEM_MB)) || warn "${mem_mb} MB of memory; 2 GB or more is recommended"
}

# Which container engine the sandbox plane runs on (`NOITE_ENGINE`,
# default `docker`): validate early so a typo refuses before anything is
# installed, and default the engine from the first run into `.env` (see
# write_config) so later re-runs and the runner agree.
resolve_engine() {
  if [[ -n "${NOITE_ENGINE:-}" ]]; then
    NOITE_ENGINE_WAS_SET=1
  else
    NOITE_ENGINE_WAS_SET=0
  fi
  NOITE_ENGINE="$(printf '%s' "${NOITE_ENGINE:-docker}" | tr 'A-Z' 'a-z' | tr -d '[:space:]')"
  case "$NOITE_ENGINE" in
    docker | podman) ;;
    *)
      die "NOITE_ENGINE=\"$NOITE_ENGINE\": want docker or podman (unset stays docker)"
      ;;
  esac
  export NOITE_ENGINE NOITE_ENGINE_WAS_SET
}

# Podman socket the `docker` CLI composes against in podman mode.
PODMAN_SOCKET="${PODMAN_SOCKET:-/run/podman/podman.sock}"

setup_engine() {
  if [[ "$NOITE_ENGINE" == "podman" ]]; then
    setup_podman
  else
    install_docker
  fi
}

install_docker() {
  step "Checking Docker"
  if ! have docker; then
    info "installing Docker Engine from get.docker.com"
    curl -fsSL https://get.docker.com | sh >/dev/null
  fi
  if have systemctl; then
    systemctl enable --now docker >/dev/null 2>&1 || true
  fi
  docker compose version >/dev/null 2>&1 || die "the Docker Compose plugin is missing: apt-get install docker-compose-plugin"
  docker info >/dev/null 2>&1 || die "the Docker daemon is not running: systemctl start docker"
  info "$(docker --version)"
}

# Rootful Podman as the container engine (stack spec §14): socket-activated
# (zero idle daemon), composed against through the `docker` CLI — the
# installer's compose helper, the upgrade checks and every printed operator
# command keep saying `docker compose`. A `noite-podman` CLI context points
# the CLI at the Podman socket (never DOCKER_HOST: compose.yaml
# interpolates that into the runner container, where the in-container
# socket path must stay /var/run/docker.sock).
setup_podman() {
  step "Checking Podman"
  if ! have podman; then
    if have apt-get; then
      info "installing Podman from apt"
      apt-get update -qq >/dev/null 2>&1 || true
      DEBIAN_FRONTEND=noninteractive apt-get install -y -qq podman >/dev/null || die "could not install podman (apt-get install podman)"
    else
      die "podman is not installed: install Podman 4.1+ with socket activation (apt-get install podman), then re-run"
    fi
  fi
  if have systemctl; then
    systemctl enable --now podman.socket >/dev/null 2>&1 || die "could not start podman.socket: systemctl enable --now podman.socket"
  fi
  [[ -S "$PODMAN_SOCKET" ]] || die "no Podman socket at $PODMAN_SOCKET: systemctl enable --now podman.socket (or set PODMAN_SOCKET)"
  info "$(podman --version), socket $PODMAN_SOCKET"
  ensure_docker_cli
  if docker context inspect noite-podman >/dev/null 2>&1; then
    docker context update noite-podman --docker "host=unix://$PODMAN_SOCKET" >/dev/null
  else
    docker context create noite-podman --docker "host=unix://$PODMAN_SOCKET" >/dev/null
  fi
  docker context use noite-podman >/dev/null
  info "docker CLI talks to Podman through the noite-podman context"
  docker compose version >/dev/null 2>&1 || die "the Docker Compose plugin is missing: apt-get install docker-compose-plugin"
  docker info >/dev/null 2>&1 || die "the Podman socket does not answer through the docker CLI: curl --unix-socket $PODMAN_SOCKET http://localhost/_ping"
}

# The `docker` CLI (with the Compose plugin) is the operator interface even
# in podman mode: compose, the upgrade checks and the printed commands all
# go through it. Install only the CLI and the plugin from Docker's apt repo:
# never the daemon (docker-ce) or containerd — the point of Podman is no
# resident daemon. Non-apt hosts install them by hand and re-run.
ensure_docker_cli() {
  if have docker && docker compose version >/dev/null 2>&1; then
    return 0
  fi
  have apt-get || die "the docker CLI is missing: install docker-ce-cli and the compose plugin by hand (https://docs.docker.com/engine/install), then re-run"
  info "installing the Docker CLI and Compose plugin only (no daemon)"
  # Overridable for tests (the defaults are the system paths).
  local keyring="${DOCKER_APT_KEYRING:-/etc/apt/keyrings/docker.asc}"
  local source_list="${DOCKER_APT_SOURCE:-/etc/apt/sources.list.d/docker.list}"
  install -m 0755 -d "$(dirname "$keyring")"
  local distro="${DOCKER_DISTRO:-}"
  if [[ -z "$distro" ]]; then
    distro=$(. /etc/os-release && printf '%s' "${ID:-}") || die "cannot read /etc/os-release for the Docker apt repo"
  fi
  case "$distro" in
    debian | ubuntu | raspbian) ;;
    *) die "the docker CLI is missing and $distro is not Debian/Ubuntu: install docker-ce-cli and the compose plugin by hand (https://docs.docker.com/engine/install), then re-run" ;;
  esac
  curl -fsSL "https://download.docker.com/linux/$distro/gpg" -o "$keyring" || die "could not download the Docker apt key"
  chmod a+r "$keyring"
  printf '%s\n' "deb [arch=$(dpkg --print-architecture) signed-by=$keyring] https://download.docker.com/linux/$distro $(. /etc/os-release && printf '%s' "${VERSION_CODENAME:-}") stable" > "$source_list" || die "cannot write the Docker apt source"
  apt-get update -qq >/dev/null 2>&1 || die "apt-get update failed for the Docker apt repo"
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq docker-ce-cli docker-compose-plugin >/dev/null || die "could not install docker-ce-cli docker-compose-plugin"
  docker compose version >/dev/null 2>&1 || die "the Docker Compose plugin is still missing after installing docker-compose-plugin"
}

# A host under 4 GB builds while serving; one transient peak (a build step or
# a RustFS burst) can OOM-kill RustFS or Caddy and take the edge with it.
# A small swapfile is that safety net and the build leaf's bounded overflow
# (RUNNER_BUILD_SWAP_MB, the host's swap split across build slots): a build
# that outgrows RUNNER_BUILD_MEMORY_MB swaps the difference instead of
# thrashing at its cap, and fleets still keep zero swap. Idempotent; a host
# where swapon is not permitted (a container, OpenVZ) warns and continues.
ensure_swap() {
  step "Checking swap"
  if [[ "$NOITE_SWAP" != "1" ]]; then
    info "NOITE_SWAP=0: leaving the host's swap alone"
    return 0
  fi
  if [[ -f /.dockerenv || -f /run/.containerenv ]]; then
    info "inside a container: swap belongs to the host"
    return 0
  fi
  local mem_mb
  mem_mb=$(awk '/MemTotal/ { print int($2 / 1024) }' /proc/meminfo)
  if ((mem_mb >= 4096)); then
    info "${mem_mb} MB of memory; swap is optional"
    return 0
  fi
  if swapon --show --noheadings 2>/dev/null | grep -q .; then
    info "swap already active"
    return 0
  fi
  local size_mb=$((mem_mb / 2))
  ((size_mb < 1024)) && size_mb=1024
  ((size_mb > 2048)) && size_mb=2048
  local avail_kb
  avail_kb=$(df -Pk / | awk 'NR == 2 { print $4 }')
  if ((avail_kb < (size_mb + 3072) * 1024)); then
    warn "skipping ${size_mb} MB swap: $((avail_kb / 1024)) MB free on /, ${size_mb} MB plus 3 GB headroom needed"
    return 0
  fi
  if [[ -L /noite.swap ]]; then
    die "refusing to follow a symlink at /noite.swap"
  fi
  if [[ ! -f /noite.swap ]]; then
    if ! fallocate -l "${size_mb}M" /noite.swap 2>/dev/null; then
      rm -f /noite.swap
      if ! dd if=/dev/zero of=/noite.swap bs=1M count="$size_mb" status=none; then
        warn "could not create /noite.swap; continuing without swap"
        rm -f /noite.swap
        return 0
      fi
    fi
  fi
  chmod 600 /noite.swap
  if ! mkswap /noite.swap >/dev/null 2>&1; then
    warn "mkswap /noite.swap failed; continuing without swap"
    return 0
  fi
  if ! swapon /noite.swap 2>/dev/null; then
    warn "swapon is not permitted on this host (OpenVZ or an unusual filesystem); continuing without swap"
    rm -f /noite.swap
    return 0
  fi
  grep -qE '^[[:space:]]*/noite\.swap[[:space:]]' /etc/fstab ||
    echo '/noite.swap none swap sw 0 0' >>/etc/fstab
  printf 'vm.swappiness=10\n' >/etc/sysctl.d/99-noite-swap.conf
  sysctl -q -p /etc/sysctl.d/99-noite-swap.conf 2>/dev/null || true
  info "${size_mb} MB swapfile at /noite.swap (swappiness 10)"
}

compose() {
  local compose_files=(-f "$NOITE_DIR/compose.yaml")
  if is_multi_tenancy && [ -f "$NOITE_DIR/compose.multi.yaml" ]; then
    compose_files+=(-f "$NOITE_DIR/compose.multi.yaml")
  fi
  if [ -f "$NOITE_DIR/compose.tunnel.yaml" ]; then
    compose_files+=(-f "$NOITE_DIR/compose.tunnel.yaml")
  fi
  docker compose "${compose_files[@]}" "$@"
}

# Operator overlays preserved across upgrades: the multi-tenant cgroup
# grant, and a hand-placed tunnel overlay that mounts the Cloudflare
# credentials the runner needs when NOITE_INGRESS=tunnel. Dropping either
# on upgrade recreates the container without them (503s, or a runner that
# exits at boot on the missing credentials file).

# Mirror the runner's parse_tenancy (and docker/lib.sh is_multi_tenancy):
# explicit NOITE_TENANCY wins (blank = unset); otherwise a localhost-family
# BASE_DOMAIN means single, anything else means multi. install.sh is fetched
# standalone via curl, so this duplicates lib.sh instead of sourcing it.
is_multi_tenancy() {
  local tenancy base
  tenancy="$(printf '%s' "$(env_get NOITE_TENANCY)" | tr 'A-Z' 'a-z' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
  case "$tenancy" in
    single) return 1 ;;
    multi | cloud) return 0 ;;
  esac
  base="$(env_get BASE_DOMAIN)"
  base="$(printf '%s' "${base:-localhost}" | tr 'A-Z' 'a-z' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//;s/\.*$//')"
  case "$base" in
    localhost | *.localhost) return 1 ;;
    *) return 0 ;;
  esac
}

# The `-f` flags an operator must pass to reproduce `compose` above outside
# the installer (empty on single installs without a tunnel overlay).
compose_hint() {
  local hint=""
  if is_multi_tenancy && [ -f "$NOITE_DIR/compose.multi.yaml" ]; then
    hint="-f compose.yaml -f compose.multi.yaml"
  fi
  if [ -f "$NOITE_DIR/compose.tunnel.yaml" ]; then
    if [ -n "$hint" ]; then
      hint="$hint -f compose.tunnel.yaml"
    elif is_multi_tenancy; then
      hint="-f compose.yaml -f compose.tunnel.yaml"
    else
      hint="-f compose.tunnel.yaml"
    fi
  fi
  printf '%s' "$hint"
}

check_ports() {
  if [[ -f "$NOITE_DIR/compose.yaml" && -n "$(compose ps -q noite 2>/dev/null)" ]]; then
    return 0
  fi
  have ss || return 0
  local port
  for port in 80 443; do
    if [[ -n "$(ss -ltnH "sport = :$port" 2>/dev/null)" ]]; then
      die "port $port is already in use; Noite's edge needs 80 and 443"
    fi
  done
}

public_ip() {
  local ip url
  for url in https://api.ipify.org https://icanhazip.com; do
    ip=$(curl -4 -fsS --max-time 5 "$url" 2>/dev/null | tr -d '[:space:]') || true
    if [[ "$ip" =~ ^[0-9]+(\.[0-9]+){3}$ ]]; then
      printf '%s' "$ip"
      return 0
    fi
  done
  hostname -I 2>/dev/null | awk '{ print $1 }'
}

rand_hex() { od -An -tx1 -N"$1" /dev/urandom | tr -d ' \n'; }

# Last value of KEY in .env, empty when absent (never fails: callers assign
# it under `set -e`, and grep's no-match status would abort the script).
env_get() { { grep -E "^$1=" "$NOITE_DIR/.env" 2>/dev/null || true; } | tail -n 1 | cut -d= -f2-; }

# Set KEY=VALUE in .env, replacing an existing line.
env_set() {
  local key="$1" value="$2" file="$NOITE_DIR/.env" tmp
  if grep -qE "^$key=" "$file"; then
    tmp=$(mktemp)
    awk -v k="$key" -v v="$value" 'index($0, k "=") == 1 { print k "=" v; next } { print }' "$file" >"$tmp"
    cat "$tmp" >"$file"
    rm -f "$tmp"
  else
    printf '%s=%s\n' "$key" "$value" >>"$file"
  fi
}

choose_domain() {
  local ip default answer=""
  ip=$(public_ip)
  default="${ip:+$ip.sslip.io}"
  if [[ -n "${NOITE_DOMAIN:-}" ]]; then
    answer="$NOITE_DOMAIN"
  elif can_ask; then
    info "Noite serves api.<domain>, git.<domain> and *.<domain> (one per app)."
    info "Point them at ${ip:-this server}, or press Enter for sslip.io to try it without DNS."
    printf '    Base domain [%s]: ' "$default" >/dev/tty
    read -r answer </dev/tty || true
  else
    warn "no terminal to ask on (\`curl | sudo bash\` runs this in the background); set NOITE_DOMAIN to choose"
  fi
  DOMAIN="${answer:-$default}"

  DOMAIN=$(printf '%s' "$DOMAIN" | tr '[:upper:]' '[:lower:]' | sed -E 's#^https?://##; s#/.*$##')
  [[ -n "$DOMAIN" ]] || die "no public IP found: set NOITE_DOMAIN (curl … | NOITE_DOMAIN=example.com bash -s install)"
  [[ "$DOMAIN" =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$ ]] ||
    die "\"$DOMAIN\" is not a domain name"

  # sslip.io and nip.io resolve to the IP inside the name: nothing to check.
  case "$DOMAIN" in
    *sslip.io | *nip.io) return 0 ;;
  esac
  local resolved
  resolved=$(timeout 5 getent ahostsv4 "api.$DOMAIN" 2>/dev/null | awk 'NR == 1 { print $1 }') || true
  if [[ -n "$ip" && "$resolved" != "$ip" ]]; then
    warn "api.$DOMAIN resolves to ${resolved:-nothing}, not $ip; certificates issue once DNS points here"
  fi
}

# The installer asks one question (the base domain, above) and nothing else:
# operator identity is a grant minted on the server after the stack is up
# (`noite-runner admin init`), never an address collected here.

# Set KEY to VALUE when .env has no value for it (absent or empty).
# `--allow-empty` keeps a present-but-empty line as a deliberate choice.
env_default() {
  local allow_empty=0
  if [[ "$1" == "--allow-empty" ]]; then
    allow_empty=1
    shift
  fi
  local key="$1" value="$2"
  if [[ -n "$(env_get "$key")" ]]; then
    return 0
  fi
  if [[ "$allow_empty" -eq 1 ]] && grep -qE "^$key=" "$NOITE_DIR/.env"; then
    return 0
  fi
  env_set "$key" "$value"
  ENV_ADDED+=("$key")
}

# Like env_default, but a value matching compose.yaml's dev default (the glob
# in $3) counts as missing too: with it the runner refuses to boot on a real
# domain, so that install never served and nothing depends on the value.
env_secret() {
  local key="$1" value="$2" dev_glob="$3" current
  current=$(env_get "$key")
  # shellcheck disable=SC2053 # $dev_glob is a glob on purpose
  if [[ -n "$current" && "$current" == $dev_glob ]]; then
    env_set "$key" "$value"
    ENV_ADDED+=("$key")
    return 0
  fi
  env_default "$key" "$value"
}

# Pre-reset installs (Noite 0.1.0 alpha/beta, any `CELLD_*` in .env) cannot be
# upgraded: nothing reads or migrates their .env, volumes or bucket. `main`
# refuses right after the system check, before Docker, swap, the compose
# files or .env are touched — `--yes` must not bypass this — with the
# reinstall steps. Fresh installs (no .env yet) have nothing to refuse. The
# runner repeats this refusal at boot.
refuse_prereset_install() {
  [[ -f "$NOITE_DIR/.env" ]] || return 0
  local stale=""
  if grep -qE '^CELLD_[A-Za-z0-9_]+=' "$NOITE_DIR/.env" 2>/dev/null; then
    stale="stale CELLD_* settings"
  fi
  if grep -qE '^NOITE_IMAGE=.*:0\.1\.0-' "$NOITE_DIR/.env" 2>/dev/null; then
    stale="${stale:+$stale and }a pre-reset 0.1.0 image pin"
  fi
  [[ -n "$stale" ]] || return 0
  die "pre-reset install ($stale): this install was written by Noite 0.1.0 (alpha/beta) before the 0.2.0 beta reset and cannot be upgraded. Across the 0.2.0 beta reset: reinstall, no upgrade. To start fresh: (1) optionally back up first (https://noite.now/self-hosting/operations#backups); (2) cd $NOITE_DIR && docker compose down -v (multi installs add -f compose.yaml -f compose.multi.yaml); (3) move the old .env aside (the installer refuses a .env with CELLD_* or a 0.1.0 image pin); (4) empty the bucket, or point the fresh install at an empty bucket or prefix; (5) re-run this installer. The moved-aside .env still holds secrets: keep it chmod 600 and delete it securely once the reinstall works."
}

# Everything the runner needs to boot on a real domain, with the defaults a
# first install writes. A re-run fills in what an older or hand-edited .env
# lacks instead of leaving the runner to refuse its config; a value that is
# set is never touched. A localhost .env is a dev setup that compose.yaml's
# defaults already serve, so it is left alone. Operator identity lives in
# the runner database (grants), not in .env: nothing here mints or stores
# credentials beyond the shared edge bearer and the bucket keys.
ensure_env_defaults() {
  ENV_ADDED=()
  # A `localhost`-family .env is a dev setup that compose.yaml's defaults
  # already serve, so only its domain is recorded (so later installer runs
  # can keep it without prompting or choosing a public sslip domain). No
  # secrets or public ports are written.
  case "$DOMAIN" in
  localhost | *.localhost)
    env_default BASE_DOMAIN "$DOMAIN"
    return 0 ;;
  esac
  # `resolve_engine` normalizes this in the real flow; tests and hand runs
  # of `write_config` alone get the same default here.
  NOITE_ENGINE="${NOITE_ENGINE:-docker}"
  env_default BASE_DOMAIN "$DOMAIN"
  env_default GIT_PUBLIC_BASE "https://git.$DOMAIN"
  env_default HTTP_PORT 80
  env_default HTTPS_PORT 443
  env_secret RUNNER_TOKEN "$(rand_hex 32)" "dev-runner-token"
  env_secret RUSTFS_ACCESS_KEY "noite$(rand_hex 8)" "noiteaccess"
  env_secret RUSTFS_SECRET_KEY "$(rand_hex 24)" "noitesecretnoitesecretnoite12"
  # An explicit NOITE_ENGINE on this run switches the install (it wins over
  # the stored value); otherwise the stored value survives the re-run.
  if [[ "${NOITE_ENGINE_WAS_SET:-0}" == "1" ]]; then
    env_set NOITE_ENGINE "$NOITE_ENGINE"
  else
    env_default NOITE_ENGINE "$NOITE_ENGINE"
  fi
  sync_engine_socket
}

# Keep DOCKER_SOCKET (the host path mounted at /var/run/docker.sock) on the
# current engine's default. A missing value is only written for podman
# (docker is compose.yaml's default, so a fresh docker install stays
# minimal); a value equal to either engine's default follows an engine
# switch automatically; a deliberate custom path is never touched.
sync_engine_socket() {
  local current default
  if [[ "$NOITE_ENGINE" == "podman" ]]; then
    default="$PODMAN_SOCKET"
  else
    default="/var/run/docker.sock"
  fi
  current="$(env_get DOCKER_SOCKET)"
  if [[ -z "$current" ]]; then
    if [[ "$NOITE_ENGINE" == "podman" ]]; then
      env_set DOCKER_SOCKET "$default"
      ENV_ADDED+=("DOCKER_SOCKET")
    fi
    return 0
  fi
  case "$current" in
    /var/run/docker.sock | /run/podman/podman.sock | "$PODMAN_SOCKET")
      if [[ "$current" != "$default" ]]; then
        env_set DOCKER_SOCKET "$default"
        ENV_ADDED+=("DOCKER_SOCKET")
      fi
      ;;
  esac
}

write_config() {
  step "Writing $NOITE_DIR"
  mkdir -p "$NOITE_DIR"
  local url="https://raw.githubusercontent.com/$NOITE_REPO/$NOITE_REF/docker/compose.yaml" tmp
  tmp=$(mktemp)
  curl -fsSL "$url" -o "$tmp" || die "could not download $url"
  grep -q '^services:' "$tmp" || die "$url is not a compose file"
  install -m 0644 "$tmp" "$NOITE_DIR/compose.yaml"
  # The multi-tenant cgroup grant: referenced when .env says
  # NOITE_TENANCY=multi or cloud (see compose()). Downloaded always so an
  # install can switch tenancy with a re-run; single installs never reference it.
  url="https://raw.githubusercontent.com/$NOITE_REPO/$NOITE_REF/docker/compose.multi.yaml"
  curl -fsSL "$url" -o "$tmp" || die "could not download $url"
  grep -q 'apparmor' "$tmp" || die "$url is not the multi override"
  install -m 0644 "$tmp" "$NOITE_DIR/compose.multi.yaml"
  rm -f "$tmp"

  local fresh=0
  if [[ -f "$NOITE_DIR/.env" ]]; then
    # The domain and secrets are fixed at first install: renaming BASE_DOMAIN
    # later strands deploys and certificates, and the bucket keys guard
    # existing data. Only what is missing gets a default
    # (ensure_env_defaults); a set value is kept.
    DOMAIN=$(env_get BASE_DOMAIN)
    if [[ -z "$DOMAIN" ]]; then
      if [[ -n "${NOITE_DOMAIN:-}" ]]; then
        warn "$NOITE_DIR/.env has no BASE_DOMAIN; choosing one now"
        choose_domain
      else
        DOMAIN="noite.localhost"
        warn "$NOITE_DIR/.env has no BASE_DOMAIN; keeping the dev default $DOMAIN"
      fi
    elif [[ -n "${NOITE_DOMAIN:-}" && "$NOITE_DOMAIN" != "$DOMAIN" ]]; then
      warn "keeping BASE_DOMAIN=$DOMAIN (uninstall to start over)"
    else
      info "keeping .env (BASE_DOMAIN=$DOMAIN)"
    fi
  else
    fresh=1
    choose_domain
    umask 077
    cat >"$NOITE_DIR/.env" <<EOF
# Written by install.sh on $(date -u +%Y-%m-%dT%H:%M:%SZ). Every variable is
# documented in docker/compose.yaml and .env.example; apply changes with
#   cd $NOITE_DIR && docker compose up -d
# (multi installs add -f compose.yaml -f compose.multi.yaml to every
# recreating command; the installer does it itself on re-run)
#
# BASE_DOMAIN is fixed once apps exist: renaming it strands deploys and
# certificates. The RustFS keys guard the bundled bucket's data.
#
# Multi-tenant installs (letting other people push code) need
# NOITE_TENANCY=multi (or cloud) plus the cgroup grant: re-run this installer
# after setting it and the installer layers compose.multi.yaml on (single
# installs need nothing). Without the grant a multi/cloud install stays at 503 on /ready.
#NOITE_TENANCY=single

EOF
    info "generating .env with fresh secrets (BASE_DOMAIN=$DOMAIN)"
  fi
  ensure_env_defaults
  if [[ "$fresh" -eq 0 && ${#ENV_ADDED[@]} -gt 0 ]]; then
    info "added the missing settings to .env: ${ENV_ADDED[*]}"
  fi
  env_set NOITE_IMAGE "$NOITE_IMAGE_REPO:$NOITE_VERSION"

  if [[ -n "${NOITE_TELEMETRY:-}" ]]; then
    env_set NOITE_TELEMETRY "$NOITE_TELEMETRY"
  fi
  if [[ -n "${NOITE_UPDATE_CHECK:-}" ]]; then
    env_set NOITE_UPDATE_CHECK "$NOITE_UPDATE_CHECK"
  fi
}

open_firewall() {
  have ufw || return 0
  ufw status 2>/dev/null | grep -q '^Status: active' || return 0
  step "Opening 80/tcp and 443/tcp in ufw"
  ufw allow 80/tcp >/dev/null
  ufw allow 443/tcp >/dev/null
}

# An upgrade recreates the container only when the pulled image differs from
# the one that is running: a re-run against the same tag changes nothing and
# must not ask for anything.
will_restart() {
  local cid running target
  cid=$(compose ps -q noite 2>/dev/null | head -n 1)
  [[ -n "$cid" ]] || return 1
  running=$(docker inspect --format '{{.Image}}' "$cid" 2>/dev/null || true)
  target=$(docker image inspect --format '{{.Id}}' "$(env_get NOITE_IMAGE)" 2>/dev/null || true)
  [[ -n "$running" && -n "$target" && "$running" != "$target" ]]
}

# One container runs the runner and every fleet, so replacing it restarts the
# tenants with it. They cold-boot behind the edge (a request in that window is
# held and served once the fleet is up — measured ~2-5 s for 5-15 apps on a
# 32-core host; past the edge's 20 s hold a short "starting" page answers), and
# the edge is serving again within a few seconds. Say so before recreating, and
  # ask once when there is a terminal to ask on (`--yes` / `NOITE_YES=1` skips).
confirm_upgrade() {
  will_restart || return 0
  local channel
  channel="${NOITE_VERSION:-$(env_get NOITE_IMAGE)}"
  if [[ "$CONFIRM_SKIP" -eq 1 ]]; then
    warn "upgrade: the runner and every tenant fleet restart (target $channel)"
    return 0
  fi
  if can_ask; then
    warn "this upgrade recreates the container: the runner and every tenant fleet restart"
    info "Tenant requests are held at the edge and served as each fleet cold-boots (a few seconds for"
    info "most installs; past 20 s the app answers a short \"starting\" page that reloads itself)."
    printf '    Upgrade to %s now? [y/N] ' "$channel" >/dev/tty
    local answer=""
    read -r answer </dev/tty || true
    case "$answer" in
      y | Y | yes | YES) return 0 ;;
      *)
        die "upgrade cancelled: nothing was recreated (the new image is pulled; re-run with --yes or NOITE_YES=1 to skip this prompt)"
        ;;
    esac
  fi
  warn "upgrade: the runner and every tenant fleet restart (target $channel); no terminal to confirm on (NOITE_YES=1 skips this warning)"
}

start_stack() {
  step "Starting Noite"
  compose pull --quiet
  confirm_upgrade
  compose up -d --remove-orphans

  info "waiting for /ready (the first boot reconciles; this can take a few minutes)"
  local waited=0 body
  while ((waited < READY_TIMEOUT_S)); do
    if compose exec -T noite curl -fs -m 5 http://127.0.0.1:8080/ready >/dev/null 2>&1; then
      info "ready"
      return 0
    fi
    sleep 5
    waited=$((waited + 5))
  done
  body=$(compose exec -T noite curl -s -m 5 http://127.0.0.1:8080/ready 2>/dev/null || true)
  warn "not ready after ${READY_TIMEOUT_S}s: ${body:-no answer from the runner}"
  die "inspect with: cd $NOITE_DIR && docker compose $(compose_hint) logs -f noite"
}

# How an operator gets back in after losing their passkey: mint a one-time
# Noite ID recovery link over the local admin socket. The socket is root-only,
# so anyone able to run this already owns the host — it grants nothing that
# access did not.
recovery_note() {
  local files=""
  files=$(compose_hint)
  files=${files:+ $files}
  printf '%s' "Lost your passkey? from this server: cd $NOITE_DIR && docker compose$files exec -T noite noite-runner admin recover --principal <id>"
}

summary() {
  # Multi installs manage two compose files; every operator-run command below
  # must name both (empty on single installs).
  local files=""
  files=$(compose_hint)
  files=${files:+ $files}
  local engine_note=""
  if [[ "${NOITE_ENGINE:-docker}" == "podman" ]]; then
    engine_note="  Engine       rootful Podman ($PODMAN_SOCKET) via the noite-podman docker context"
  fi
  cat <<EOF

${GREEN}${BOLD}Noite is running.${RESET}

  Apps         https://<slug>.$DOMAIN
  Git          https://git.$DOMAIN/<slug>
  API          https://api.$DOMAIN
${engine_note:+$engine_note}

$(first_run_note)

${YELLOW}${BOLD}Telemetry.${RESET} On by default: once a day this install sends Noite's maintainers
an anonymous, count-only summary (version, platform, apps, deploys, users) — no
domains, names, emails or IPs. Turn it off with NOITE_TELEMETRY=0 in $NOITE_DIR/.env and run
  cd $NOITE_DIR && docker compose$files up -d

  Config       $NOITE_DIR/.env (keep it: it holds the secrets)
  Logs         cd $NOITE_DIR && docker compose$files logs -f
  $(recovery_note)
  Upgrade      re-run this installer: a new image restarts the runner and every
               app (it warns and asks first); read CHANGELOG.md's
               "Operator action required" before you do
  Docs         https://noite.now/self-hosting/install
EOF
}

# What the operator must do before any dashboard or CLI can talk to this
# runner: mint the first operator grant on the server (`admin init` prints
# the bearer once — keep it like a password — plus a one-time Noite ID signup
# link at https://id.<domain>), then pair the browser at
# https://app.noite.now by approving its challenge from the same server.
first_run_note() {
  local files=""
  files=$(compose_hint)
  files=${files:+ $files}
  printf '%s\n' "${YELLOW}${BOLD}Pair the dashboard.${RESET} Noite has no control UI: this runner trusts only grants it minted."
  printf '%s\n' "On this server, mint the first operator grant (its bearer prints once — keep it like a password — plus a one-time Noite ID signup link at https://id.$DOMAIN; open it in your browser and create a passkey):"
  printf '%s\n' "  cd $NOITE_DIR && docker compose$files exec -T noite noite-runner admin init"
  printf '%s\n' "Then open https://app.noite.now, point it at https://api.$DOMAIN, and approve its pairing"
  printf '%s\n' "challenge (the dashboard shows the exact command — copy it, with its scopes and --instance):"
  printf '%s' "  cd $NOITE_DIR && docker compose$files exec -T noite noite-runner admin approve create --principal <id> --scope project:read --scope project:deploy --instance --challenge <challenge>"
  printf '%s\n' "The dashboard then signs you in through Noite ID on https://id.$DOMAIN and OAuth on https://api.$DOMAIN (short-lived token it keeps in memory; MCP clients pair the same way - see self-hosting docs)."
}

# `run.sh` passes through whatever follows `install` (it consumes --pre
# itself, as NOITE_REF + NOITE_VERSION); `--yes` is defined here.
parse_args() {
  while (($#)); do
    case "$1" in
      --yes | -y) CONFIRM_SKIP=1; shift ;;
      "") shift ;;
      *) warn "ignoring unknown argument \"$1\" (only --yes is understood)"; shift ;;
    esac
  done
}

main() {
  parse_args "$@"
  check_system
  refuse_prereset_install
  resolve_engine
  setup_engine
  ensure_swap
  check_ports
  write_config
  open_firewall
  start_stack
  summary
}

# Sourcing (the bun test suite) defines the functions without running the
# install; executing runs it — including through `bash -c`, where BASH_SOURCE
# is unset (that is how run.sh invokes the installer). Nothing runs before
# main on the last line, so a truncated download never runs half an install.
if [[ "${BASH_SOURCE[0]-}" == "" || "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
