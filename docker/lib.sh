#!/bin/sh
# Shared helpers for the standalone docker/*.sh scripts (doctor, backup,
# restore, usage, e2e-local). Sourced, never executed: each script cd's to the
# repo root and then `. "$(dirname "$0")/lib.sh"`.
#
# install.sh and uninstall.sh deliberately do not use this file: run.sh fetches
# each of them from a raw URL (`curl … | bash`), so they must stay
# self-contained.

# Export ./.env into the environment. install.sh never writes COMPOSE, so this
# only carries HTTP_PORT/RUNNER_TOKEN and the S3 settings to curl and the
# engine CLI.
load_env() {
  if [ -f .env ]; then
    set -a
    # shellcheck disable=SC1091
    . ./.env
    set +a
  fi
}

# Engine detection: prefer docker, then let an explicit COMPOSE win (the
# Makefile exports COMPOSE, and it is the operator's engine choice). Sets
# ENGINE (docker|podman), COMPOSE ("docker compose"|"podman compose") and CLI
# (the engine binary, for run/ps/volume).
detect_engine() {
  if command -v docker >/dev/null 2>&1; then
    ENGINE=docker
  else
    ENGINE=podman
  fi
  case "${COMPOSE:-}" in
  *"docker compose"*) ENGINE=docker ;;
  *"podman compose"*) ENGINE=podman ;;
  esac
  COMPOSE="$ENGINE compose"
  CLI="$ENGINE"
}

# pick_tar_image <verb> <hint>: set HELPER to the first available image that
# carries tar, trying NOITE_BACKUP_IMAGE, NOITE_IMAGE and the usual local tags.
# `verb` names the operation in the error (tar/untar); `hint` is the line below.
pick_tar_image() {
  helper_verb="$1"
  helper_hint="$2"
  HELPER=""
  for candidate in "${NOITE_BACKUP_IMAGE:-}" "${NOITE_IMAGE:-}" noite:local noite-dev:local ghcr.io/ryuzcorp/noite:alpha; do
    if [ -n "$candidate" ] && "$ENGINE" image inspect "$candidate" >/dev/null 2>&1; then
      HELPER="$candidate"
      break
    fi
  done
  if [ -z "$HELPER" ]; then
    echo "error: no image available to ${helper_verb} the volumes with." >&2
    echo "  ${helper_hint}" >&2
    exit 1
  fi
}

# remove_project <project>...: remove a compose project's containers and named
# volumes. Needed because podman-compose's `down -v` aborts on the first
# missing container and then leaves containers and volumes behind (a stale
# bucket still holds the last run's accounts). Volumes are matched in-shell:
# the engine `name=` filter is a substring match on docker (so `^noite_`
# matches nothing there) and a regex on podman — anchoring with grep behaves
# the same on both.
remove_project() {
  for p in "$@"; do
    for k in com.docker.compose.project io.podman.compose.project; do
      ids="$("$CLI" ps -aq --filter "label=$k=$p" 2>/dev/null || true)"
      # shellcheck disable=SC2086
      [ -z "$ids" ] || "$CLI" rm -f $ids >/dev/null
    done
    vols="$("$CLI" volume ls -q 2>/dev/null | grep "^${p}_" || true)"
    # Sibling containers the stack spawned through the engine socket carry
    # no compose labels (the sandbox relay mounts the data volume with only
    # a `noite.relay` label), so the loop above never reaps them — and one
    # left holding a volume fails the rm below with "volume is in use"
    # (the upgrade lane died at teardown after going green). Reap whatever
    # still mounts the project's volumes first; the names are
    # project-scoped, so only this stack's strays can match. Best-effort
    # (a concurrent sweep may win the race): the volume rm stays strict.
    # shellcheck disable=SC2086
    for v in $vols; do
      holders="$("$CLI" ps -aq --filter "volume=$v" 2>/dev/null || true)"
      # shellcheck disable=SC2086
      [ -z "$holders" ] || "$CLI" rm -f $holders >/dev/null 2>&1 || true
    done
    # shellcheck disable=SC2086
    [ -z "$vols" ] || "$CLI" volume rm -f $vols >/dev/null
  done
}

# old_lane_files <tag> <dest>: materialize a previous release's own lane
# config for the upgrade lane's old side. The old stack must boot and be
# probed with its own release's files, never the tree's: a rename between
# releases (celld to Cello 0.1.0 moved the health path and the diagnose
# binary) leaves the old stack failing the tree's readiness probes, so the
# lane reports "old stack never became ready" for a healthy seed. Writes
# docker/{compose.yaml,compose.e2e.yaml,compose.slot.yaml,doctor.sh,lib.sh}
# under <dest> (the old doctor.sh sources its sibling lib.sh and treats its
# parent as the repo root) and prints <dest>/docker. Refuses when the tag
# is unreachable: silently falling back to the tree's files would repeat
# the failure this function exists to prevent.
old_lane_files() {
  _olf_tag="$1"
  _olf_dest="$2/docker"
  mkdir -p "$_olf_dest" || return 1
  for _olf_file in compose.yaml compose.e2e.yaml compose.slot.yaml doctor.sh lib.sh; do
    if ! git show "${_olf_tag}:docker/${_olf_file}" > "${_olf_dest}/${_olf_file}" 2>/dev/null; then
      echo "error: cannot read docker/${_olf_file} at ${_olf_tag}; fetch tags (git fetch --tags) or pass PREV_TAG=<reachable tag>" >&2
      return 1
    fi
  done
  chmod +x "${_olf_dest}/doctor.sh"
  printf '%s\n' "$_olf_dest"
}

# require_private_dir <dir>: ensure <dir> exists with mode 0700. Backup
# destinations hold plaintext secrets (the runner SQLite with env values,
# every tenant's objects), so they must never land in a shared directory by
# accident. A directory this creates is chmod'd 0700 outright (independent
# of the caller's umask); an existing directory that is group- or
# world-accessible is refused instead of silently re-permissioned — like
# ssh, fail loud: it may be shared with a backup agent on purpose, and that
# is the operator's call. Under `set -e` a refusal aborts the caller.
require_private_dir() {
  if [ -e "$1" ]; then
    # Numeric test (mode & 077 == 0): string-slicing `ls -ld` misses the
    # group-read bit (a 0740 dir reads as private). The operator scripts
    # run on Linux (install.sh refuses anything else, and backup.sh needs
    # GNU `timeout`), so GNU stat is the rule; the BSD form is a fallback.
    _rpd_mode="$(stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1" 2>/dev/null || true)"
    case "$_rpd_mode" in
      "" | *[!0-7]*)
        echo "error: cannot read mode of $1" >&2
        return 1
        ;;
    esac
    if [ "$(( 0${_rpd_mode} & 077 ))" -ne 0 ]; then
      echo "error: $1 is group- or world-accessible (mode ${_rpd_mode}); backups hold plaintext secrets." >&2
      echo "  chmod 700 $1 (or pick another directory) and run again." >&2
      return 1
    fi
    return 0
  fi
  mkdir -p "$1"
  chmod 700 "$1"
}

# is_multi_tenancy: mirror the runner's parse_tenancy (apps/runner/src/config.rs).
# Explicit NOITE_TENANCY wins (blank counts as unset); otherwise a
# localhost-family BASE_DOMAIN means single, anything else means multi.
# e2e-local.sh sources this file; install.sh and the Makefile carry the same
# rule inline (install.sh is fetched standalone via curl, make cannot source
# shell) — keep all three in sync with parse_tenancy.
is_multi_tenancy() {
  _tenancy="$(printf '%s' "${NOITE_TENANCY:-}" | tr 'A-Z' 'a-z' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
  case "$_tenancy" in
    single) return 1 ;;
    multi) return 0 ;;
  esac
  _base="$(printf '%s' "${BASE_DOMAIN:-localhost}" | tr 'A-Z' 'a-z' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//;s/\.*$//')"
  case "$_base" in
    localhost | *.localhost) return 1 ;;
    *) return 0 ;;
  esac
}

# require_no_docker_host: fail closed when DOCKER_HOST is exported. The
# engine switch (install.sh, migrate-engine.sh) goes through the `docker`
# CLI's `noite-podman` context — never DOCKER_HOST — because compose.yaml
# interpolates DOCKER_HOST into the runner container, where the in-container
# socket path must stay /var/run/docker.sock. An exported DOCKER_HOST would
# both steer the CLI past the active context and poison the container's own
# DOCKER_HOST with a host path that does not exist inside it.
require_no_docker_host() {
  if [ -n "${DOCKER_HOST:-}" ]; then
    echo "error: DOCKER_HOST is set (${DOCKER_HOST})." >&2
    echo "  Unset it: the engine switch goes through the docker CLI context" >&2
    echo "  (docker context use noite-podman), never DOCKER_HOST." >&2
    return 1
  fi
}

# ensure_podman_host: rootful Podman plus its socket, idempotent. Mirrors
# install.sh's setup_podman (which stays standalone — run.sh fetches it via
# curl — so the two copies must be kept in sync on purpose).
# PODMAN_SOCKET overrides the socket path; NOITE_APT controls whether apt may
# install (default 1; 0 refuses instead of installing).
ensure_podman_host() {
  if ! command -v podman >/dev/null 2>&1; then
    if [ "${NOITE_APT:-1}" = 1 ] && command -v apt-get >/dev/null 2>&1; then
      echo "==> install Podman (podman crun netavark aardvark-dns)"
      apt-get update -qq >/dev/null 2>&1 || true
      DEBIAN_FRONTEND=noninteractive apt-get install -y -qq podman crun netavark aardvark-dns || {
        echo "error: could not install podman (apt-get install podman crun netavark aardvark-dns)" >&2
        return 1
      }
    else
      echo "error: podman is not installed: install Podman 4.1+ with socket activation (apt-get install podman crun netavark aardvark-dns), then re-run" >&2
      return 1
    fi
  fi
  : "${PODMAN_SOCKET:=/run/podman/podman.sock}"
  if command -v systemctl >/dev/null 2>&1; then
    systemctl enable --now podman.socket >/dev/null 2>&1 || true
  fi
  # The systemd socket unit can report listening while its socket file never
  # appears (seen on GitHub runners): wait for the file, then fall back to
  # serving it directly.
  _podman_wait=0
  while [ ! -S "$PODMAN_SOCKET" ] && [ "$_podman_wait" -lt 30 ]; do
    sleep 1
    _podman_wait=$((_podman_wait + 1))
  done
  if [ ! -S "$PODMAN_SOCKET" ]; then
    echo "    podman.socket did not appear; serving the socket directly"
    # shellcheck disable=SC2086
    nohup podman system service --time=0 "unix://$PODMAN_SOCKET" >/tmp/podman-service.log 2>&1 &
    _podman_wait=0
    while [ ! -S "$PODMAN_SOCKET" ] && [ "$_podman_wait" -lt 60 ]; do
      sleep 1
      _podman_wait=$((_podman_wait + 1))
    done
  fi
  if [ ! -S "$PODMAN_SOCKET" ]; then
    echo "error: no Podman socket at $PODMAN_SOCKET: systemctl enable --now podman.socket (or set PODMAN_SOCKET)" >&2
    return 1
  fi
}

# ensure_podman_context: point the `docker` CLI at the Podman socket through
# the PODMAN_CONTEXT context (default `noite-podman`), creating or updating
# it. Never DOCKER_HOST (see require_no_docker_host).
ensure_podman_context() {
  : "${PODMAN_SOCKET:=/run/podman/podman.sock}"
  : "${PODMAN_CONTEXT:=noite-podman}"
  if docker context inspect "$PODMAN_CONTEXT" >/dev/null 2>&1; then
    docker context update "$PODMAN_CONTEXT" --docker "host=unix://$PODMAN_SOCKET" >/dev/null
  else
    docker context create "$PODMAN_CONTEXT" --docker "host=unix://$PODMAN_SOCKET" >/dev/null
  fi
}

# env_set KEY VALUE: replace or append KEY in ./.env (edits ./.env in cwd).
env_set() {
  _es_key="$1"
  _es_val="$2"
  _es_esc="$(printf '%s' "$_es_val" | sed 's/[|&\\]/\\&/g')"
  if grep -q "^${_es_key}=" .env; then
    sed -i "s|^${_es_key}=.*|${_es_key}=${_es_esc}|" .env
  else
    printf '%s=%s\n' "$_es_key" "$_es_val" >>.env
  fi
}

env_get() {
  { grep -E "^$1=" .env 2>/dev/null || true; } | tail -n 1 | cut -d= -f2-
}

# assert_loopback_only: fail when the rendered compose config publishes a
# container port off loopback. Reads `compose config` output on stdin, so
# tunnel installs (which publish none) pass and a stray 0.0.0.0 publish
# refuses before any container starts. Podman must not open host ports.
assert_loopback_only() {
  awk '
    function entry_bad() {
      if (pub == "" || pub == "0") return 0
      if (ip == "127.0.0.1" || ip == "::1") return 0
      if (ip ~ /^127\./) return 0
      print "non-loopback publish: " (ip == "" ? "*" : ip) ":" pub > "/dev/stderr"
      return 1
    }
    /^[[:space:]]*-[[:space:]]/ { if (entry_bad()) bad = 1; ip = ""; pub = "" }
    /^[[:space:]]*(-[[:space:]]+)?host_ip:/ { ip = $NF; gsub(/"/, "", ip) }
    /^[[:space:]]*(-[[:space:]]+)?published:/ { pub = $NF; gsub(/"/, "", pub) }
    END { if (entry_bad()) bad = 1; exit bad }
  '
}


# drop_stale_cello_bridges: delete host cello0/cello1 interfaces the
# outgoing engine left behind (best effort, always succeeds). The Docker
# plane owns host interfaces with these names (172.19/172.20); stopping
# dockerd leaves them, and a Podman netavark setup on the pre-existing
# foreign bridge can attach L2/IPAM without programming the Podman gateway
# IPs — Cello cells then hold addresses with no gateway, no DNS, and no
# routed inbound, while exec (engine API) keeps working. Called after the
# source daemon is down and before first sandbox use (nothing attaches to
# the bridges at stack boot: the runner, relay, fence, and fleets hold no
# veths), so netavark rebuilds the interfaces clean on first cell attach.
# Only the Podman direction needs this: Docker reconciles foreign cello0/1
# on its own. Silent by design (lib.sh helpers never log); the caller logs.
drop_stale_cello_bridges() {
  command -v ip >/dev/null 2>&1 || return 0
  for _br in cello0 cello1; do
    if ip link show dev "$_br" >/dev/null 2>&1; then
      ip link del dev "$_br" >/dev/null 2>&1 || true
    fi
  done
  return 0
}
