#!/bin/sh
# Move a Noite install between Docker and rootful Podman with minimal
# downtime and a tested rollback.
#
#   sh docker/migrate-engine.sh --to podman    # Docker -> rootful Podman
#   sh docker/migrate-engine.sh --to docker    # rollback (copies data back)
#   sh docker/migrate-engine.sh --to podman --finalize
#   sh docker/migrate-engine.sh --to podman --dry-run
#
# Run as root on the install host (NOITE_DIR, default /opt/noite). The stack
# is composed through the `docker` CLI in both directions — against dockerd
# via the `default` context, against rootful Podman via the `noite-podman`
# context (never DOCKER_HOST: compose.yaml interpolates that into the runner
# container, where the socket path must stay /var/run/docker.sock). If
# NOITE_DIR/noitectl exists it drives compose; otherwise
# `docker compose -p PROJECT` with the install's overlays
# (compose.multi.yaml on multi installs, compose.tunnel.yaml when present).
#
# Forward (--to podman): preflight (AppArmor, disk, stack healthy, fresh
# backup through the existing backup path), install Podman (podman, crun,
# netavark, aardvark-dns) + podman.socket, ensure the noite-podman context,
# stop the Docker stack, copy every project named volume into a same-named
# Podman volume (tar stream preserving uid/gid/modes/xattrs; file counts and
# checksums verified), switch .env (NOITE_ENGINE, DOCKER_SOCKET), start on
# Podman, wait for /ready (engine podman, relay true), smoke (HTTP routes, a
# D1 read, an R2 listing), then disable docker.service/docker.socket/
# containerd (packages and Docker volumes stay until --finalize purges them).
#
# Rollback (--to docker): stop the Podman stack, re-enable docker, copy the
# volumes back (data written on Podman after the switch comes along too),
# restore .env, start on Docker and verify. Docker volumes are never deleted
# by the forward move — only by an explicit --finalize.
#
# The backup path (backup.sh via the nightly wrapper or docker/) is
# engine-agnostic: it composes through the same CLI and active context, so it
# needs no switch of its own — only that DOCKER_HOST stays unset (lib.sh
# refuses it) and that --finalize keeps docker-ce-cli + the compose plugin.
set -eu
umask 077

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname "$0")" && pwd)"
# shellcheck source=docker/lib.sh
. "$SCRIPT_DIR/lib.sh"

TO="podman"
DRY_RUN=0
FINALIZE=0
SKIP_BACKUP=0
YES=0
NOITE_DIR="${NOITE_DIR:-/opt/noite}"

usage() {
  echo "usage: sh docker/migrate-engine.sh [--to podman|docker] [--dry-run] [--finalize] [--skip-backup] [--yes] [--dir /opt/noite]"
  echo "  --to        target engine (default podman; docker = rollback)"
  echo "  --dry-run   print every step without changing anything"
  echo "  --finalize  with --to podman on a healthy Podman stack: purge the"
  echo "              Docker daemon packages and the stale Docker volumes"
  echo "              (rollback becomes impossible)"
  echo "  --skip-backup  skip the fresh-backup preflight (rehearsal only)"
  echo "  --yes       do not ask before restarting the stack"
  echo "  --dir       install directory (default /opt/noite)"
}

_take_to=0
_take_dir=0
for arg in "$@"; do
  if [ "$_take_to" = 1 ]; then
    TO="$arg"
    _take_to=0
    continue
  fi
  if [ "$_take_dir" = 1 ]; then
    NOITE_DIR="$arg"
    _take_dir=0
    continue
  fi
  case "$arg" in
  --to)
    _take_to=1
    ;;
  --to=*)
    TO="${arg#--to=}"
    ;;
  --dry-run) DRY_RUN=1 ;;
  --finalize) FINALIZE=1 ;;
  --skip-backup) SKIP_BACKUP=1 ;;
  --yes | -y) YES=1 ;;
  --dir)
    _take_dir=1
    ;;
  --dir=*)
    NOITE_DIR="${arg#--dir=}"
    ;;
  -h | --help)
    usage
    exit 0
    ;;
  *)
    echo "error: unknown flag '${arg}'" >&2
    usage >&2
    exit 2
    ;;
  esac
done
if [ "$_take_to" = 1 ]; then
  echo "error: --to needs podman|docker" >&2
  exit 2
fi
if [ "$_take_dir" = 1 ]; then
  echo "error: --dir needs a path" >&2
  exit 2
fi

case "$TO" in
podman | docker) ;;
*)
  echo "error: --to wants podman or docker, not '${TO}'" >&2
  exit 2
  ;;
esac

if [ "$FINALIZE" = 1 ] && [ "$TO" != podman ]; then
  echo "error: --finalize only goes with --to podman" >&2
  exit 2
fi

# The operator's own shell may export NOITE_*; only --dir and the flags above
# mean anything to this script, and .env decides the rest once loaded.
log() { printf '%s\n' "$*"; }
step() { printf '\n==> %s\n' "$*"; }
warn() { printf 'warn: %s\n' "$*" >&2; }
die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}
dry() {
  if [ "$DRY_RUN" = 1 ]; then
    printf 'dry-run: %s\n' "$*"
    return 0
  fi
  return 1
}

if [ "$(id -u)" != 0 ] && [ "${MIGRATE_ALLOW_NONROOT:-0}" != 1 ]; then
  die "run as root on the install host (NOITE_DIR=${NOITE_DIR})"
fi

[ -f "$NOITE_DIR/compose.yaml" ] || die "no compose.yaml in ${NOITE_DIR} (--dir=?)"
[ -f "$NOITE_DIR/.env" ] || die "no .env in ${NOITE_DIR} (--dir=?)"

require_no_docker_host

# Everything below runs in the install dir: compose auto-loads its .env from
# the project directory (the first -f file's dir), and the wrapper/overlays
# resolve relative to it.
cd "$NOITE_DIR"
# `.env` must not override the caller's PROJECT choice (mirrors backup.sh).
_PROJECT_ARG="${PROJECT:-}"
set -a
# shellcheck disable=SC1091
. ./.env
set +a
PROJECT="${_PROJECT_ARG:-${PROJECT:-${COMPOSE_PROJECT_NAME:-noite}}}"
# The backup child (and any wrapper) must address this exact project.
export PROJECT
require_no_docker_host

# Compose file set: the base plus the multi overlay on multi installs (the
# same rule install.sh and lib.sh share) plus the tunnel overlay when the
# install has one.
FILES="-f $NOITE_DIR/compose.yaml"
if is_multi_tenancy; then
  FILES="$FILES -f $NOITE_DIR/compose.multi.yaml"
fi
if [ -f "$NOITE_DIR/compose.tunnel.yaml" ]; then
  FILES="$FILES -f $NOITE_DIR/compose.tunnel.yaml"
fi

if [ -x "$NOITE_DIR/noitectl" ]; then
  WRAPPER="$NOITE_DIR/noitectl"
else
  WRAPPER=""
fi

# The install's current engine (default docker, like compose.yaml).
CURRENT_ENGINE="$(printf '%s' "${NOITE_ENGINE:-docker}" | tr 'A-Z' 'a-z')"
case "$CURRENT_ENGINE" in
docker | podman) ;;
*)
  die "NOITE_ENGINE=\"${NOITE_ENGINE}\" in .env: want docker or podman"
  ;;
esac

if [ "$TO" = podman ]; then
  SRC_CTX="default"
  DST_CTX="${PODMAN_CONTEXT:-noite-podman}"
  SRC_ENGINE="docker"
  DST_ENGINE="podman"
else
  SRC_CTX="${PODMAN_CONTEXT:-noite-podman}"
  DST_CTX="default"
  SRC_ENGINE="podman"
  DST_ENGINE="docker"
fi

# Compose through the install's wrapper when it has one (prod noitectl),
# else straight through the docker CLI. The active context decides which
# daemon answers, so every phase sets it explicitly first.
# shellcheck disable=SC2086
ncompose() {
  if [ -n "$WRAPPER" ]; then
    "$WRAPPER" "$@"
  else
    docker compose -p "$PROJECT" $FILES "$@"
  fi
}

use_context() {
  if dry "docker context use $1"; then
    return 0
  fi
  docker context use "$1" >/dev/null
  log "    active context: $1"
}

# The helper image needs tar + sha256sum (the Noite image has both, and
# backup.sh already trusts it for volume tars).
HELPER="${NOITE_IMAGE:-ghcr.io/ryuzcorp/noite:alpha}"

# ready_body: the runner /ready through the container (no published port
# needed — tunnel installs publish none). Prints the body, fails on error.
ready_body() {
  ncompose exec -T noite curl -sS -m 10 http://127.0.0.1:8080/ready
}

# ready_check EXPECTED_ENGINE: 0 when /ready answers with that engine and the
# sandbox relay up; prints the reason otherwise.
ready_check() {
  _rc_want="$1"
  _rc_body=""
  _rc_body="$(ready_body 2>/dev/null)" || {
    echo "no /ready answer"
    return 1
  }
  _rc_engine="$(printf '%s' "$_rc_body" | grep -o '"engineName"[[:space:]]*:[[:space:]]*"[^"]*"' | head -n 1 | sed 's/.*"\([^"]*\)"$/\1/')"
  if [ "$_rc_engine" != "$_rc_want" ]; then
    echo "engine is '${_rc_engine:-unknown}', want '${_rc_want}'"
    return 1
  fi
  if ! printf '%s' "$_rc_body" | grep -q '"relay"[[:space:]]*:[[:space:]]*true'; then
    echo "sandbox relay is not true"
    return 1
  fi
  return 0
}

wait_ready() {
  _wr_want="$1"
  _wr_timeout="${2:-600}"
  _wr_wait=0
  _wr_why=""
  while [ "$_wr_wait" -lt "$_wr_timeout" ]; do
    if _wr_why="$(ready_check "$_wr_want" 2>&1)"; then
      return 0
    fi
    sleep 5
    _wr_wait=$((_wr_wait + 5))
  done
  echo "stack never became ready (${_wr_why})"
  return 1
}

# project_volumes CTX: every volume of this compose project on that engine.
project_volumes() {
  docker --context "$1" volume ls --format '{{.Name}}' 2>/dev/null | grep "^${PROJECT}_" || true
}

# copy_volume SRC_CTX DST_CTX NAME TMPDIR: stream NAME from the source engine
# to a same-named volume on the destination engine, verifying file count and
# bytes both ways. The tar flags are identical on both passes (same helper
# image), so equal bytes mean an identical tree: uid/gid, modes and xattrs
# included.
copy_volume() {
  _cv_src="$1"
  _cv_dst="$2"
  _cv_vol="$3"
  _cv_tmp="$4"
  _cv_tar="$_cv_tmp/$_cv_vol.tar"
  log "    volume ${_cv_vol}"
  if ! docker --context "$_cv_src" volume inspect "$_cv_vol" >/dev/null 2>&1; then
    die "source volume ${_cv_vol} is missing on ${SRC_ENGINE}"
  fi
  docker --context "$_cv_dst" volume rm -f "$_cv_vol" >/dev/null 2>&1 || true
  docker --context "$_cv_dst" volume create "$_cv_vol" >/dev/null || die "cannot create volume ${_cv_vol} on ${DST_ENGINE}"
  if dry "stream ${_cv_vol} ${SRC_ENGINE} -> ${DST_ENGINE}"; then
    return 0
  fi
  # `--entrypoint sh`: the helper is the Noite image, whose own entrypoint
  # would boot the runner (backup.sh does the same).
  docker --context "$_cv_src" run --rm --entrypoint sh -v "$_cv_vol:/v:ro" "$HELPER" \
    -c "tar -C /v -cf - --numeric-owner --xattrs --xattrs-include='*' --sort=name ." >"$_cv_tar" ||
    die "cannot read volume ${_cv_vol} from ${SRC_ENGINE}"
  _cv_count="$(tar -tf "$_cv_tar" 2>/dev/null | wc -l)"
  _cv_bytes="$(wc -c <"$_cv_tar")"
  log "      read ${_cv_count} entries, ${_cv_bytes} bytes"
  docker --context "$_cv_dst" run --rm -i --entrypoint sh -v "$_cv_vol:/v" "$HELPER" \
    -c "tar -C /v -xpf - --numeric-owner --xattrs --xattrs-include='*'" <"$_cv_tar" ||
    die "cannot write volume ${_cv_vol} on ${DST_ENGINE}"
  # The volume root itself (`.`) carries the engine's own create-time
  # mode/owner, which differs between Docker and Podman: normalize the
  # destination root to the source root before comparing.
  _cv_root="$(docker --context "$_cv_src" run --rm --entrypoint sh -v "$_cv_vol:/v:ro" "$HELPER" \
    -c "stat -c '%a %u %g' /v" 2>/dev/null)" || die "cannot stat ${_cv_vol} on ${SRC_ENGINE}"
  _cv_mode="${_cv_root%% *}"
  _cv_owner="$(printf '%s' "$_cv_root" | cut -d' ' -f2- | tr ' ' ':')"
  # shellcheck disable=SC2086
  docker --context "$_cv_dst" run --rm --entrypoint sh -v "$_cv_vol:/v" "$HELPER" \
    -c "chmod ${_cv_mode} /v && chown ${_cv_owner} /v" ||
    die "cannot normalize ${_cv_vol} root on ${DST_ENGINE}"
  # Verification is names + metadata + content, never raw stream bytes:
  # GNU tar records atime/ctime in pax headers, and both legitimately change
  # across the copy (reads bump atime; every extracted file gets a fresh
  # ctime), so a stream sha can never match cross-engine. mtime, mode,
  # ownership, sizes and bytes are the preserved contract. A name with a
  # newline fails the list steps loudly instead of passing silently.
  # No pipelines: dash has no pipefail, so a failed or truncated producer
  # would hide behind a succeeding sort/sha256sum. Every stage spools to a
  # file and is checked on its own.
  log "      verify names, metadata, content"
  _cv_back="$_cv_tmp/$_cv_vol.back.tar"
  docker --context "$_cv_dst" run --rm --entrypoint sh -v "$_cv_vol:/v:ro" "$HELPER" \
    -c "tar -C /v -cf - --numeric-owner --xattrs --xattrs-include='*' --sort=name ." >"$_cv_back" 2>/dev/null ||
    die "cannot read ${_cv_vol} back from ${DST_ENGINE}"
  for _cv_side in src back; do
    if [ "$_cv_side" = src ]; then _cv_file="$_cv_tar"; else _cv_file="$_cv_back"; fi
    tar -tf "$_cv_file" >"$_cv_tmp/$_cv_vol.$_cv_side.raw" 2>/dev/null ||
      die "cannot list ${_cv_vol} (${_cv_side})"
    LC_ALL=C sort "$_cv_tmp/$_cv_vol.$_cv_side.raw" >"$_cv_tmp/$_cv_vol.$_cv_side.names" ||
      die "cannot sort ${_cv_vol} names (${_cv_side})"
    tar --numeric-owner --full-time -tvf "$_cv_file" >"$_cv_tmp/$_cv_vol.$_cv_side.raw" 2>/dev/null ||
      die "cannot stat ${_cv_vol} (${_cv_side})"
    LC_ALL=C sort -k6 "$_cv_tmp/$_cv_vol.$_cv_side.raw" >"$_cv_tmp/$_cv_vol.$_cv_side.meta" ||
      die "cannot sort ${_cv_vol} metadata (${_cv_side})"
  done
  if ! diff "$_cv_tmp/$_cv_vol.src.names" "$_cv_tmp/$_cv_vol.back.names" >"$_cv_tmp/$_cv_vol.names.diff" 2>/dev/null; then
    head -n 30 "$_cv_tmp/$_cv_vol.names.diff" >&2 || true
    die "entry mismatch on ${_cv_vol} (diff above)"
  fi
  if ! diff "$_cv_tmp/$_cv_vol.src.meta" "$_cv_tmp/$_cv_vol.back.meta" >"$_cv_tmp/$_cv_vol.meta.diff" 2>/dev/null; then
    head -n 30 "$_cv_tmp/$_cv_vol.meta.diff" >&2 || true
    die "metadata mismatch on ${_cv_vol} (diff above)"
  fi
  # Both archives are written with --sort=name, so the concatenated file
  # contents come out in the same order. (A `-T names` filter cannot work
  # here: the `./` entry matches every member first and tar then reports
  # the rest "Not found in archive".)
  for _cv_side in src back; do
    if [ "$_cv_side" = src ]; then _cv_file="$_cv_tar"; else _cv_file="$_cv_back"; fi
    tar -xOf "$_cv_file" >"$_cv_tmp/$_cv_vol.content" 2>/dev/null ||
      die "cannot extract ${_cv_vol} content (${_cv_side})"
    _cv_sum="$(sha256sum "$_cv_tmp/$_cv_vol.content")" || die "cannot hash ${_cv_vol} content (${_cv_side})"
    if [ "$_cv_side" = src ]; then _cv_content="${_cv_sum%% *}"; else _cv_back_content="${_cv_sum%% *}"; fi
  done
  rm -f "$_cv_tmp/$_cv_vol.content"
  if [ "$_cv_back_content" != "$_cv_content" ]; then
    die "content mismatch on ${_cv_vol}: ${_cv_content} -> ${_cv_back_content}"
  fi
  log "      verified ${_cv_count} entries, content sha256 ${_cv_back_content}"
  rm -f "$_cv_tar" "$_cv_back" "$_cv_tmp/$_cv_vol".src.* "$_cv_tmp/$_cv_vol".back.*
}

# config_guarded: enforce the loopback-only port rule on the rendered
# compose config, failing closed when the render itself fails or is empty.
config_guarded() {
  _cg_out=""
  _cg_out="$(ncompose config 2>/dev/null)" || die "compose config failed — refusing to proceed"
  [ -n "$_cg_out" ] || die "compose config rendered empty — refusing to proceed"
  printf '%s\n' "$_cg_out" | assert_loopback_only || die "compose config publishes a non-loopback host port — Podman must not open host ports"
}

ensure_helper() {
  _eh_ctx="$1"
  _eh_what="$2"
  if docker --context "$_eh_ctx" image inspect "$HELPER" >/dev/null 2>&1; then
    return 0
  fi
  if dry "load helper image ${HELPER} onto ${_eh_what}"; then
    return 0
  fi
  log "    helper image missing on ${_eh_what}; copying it over"
  docker --context "$SRC_CTX" save "$HELPER" | docker --context "$_eh_ctx" load >/dev/null ||
    die "cannot copy helper image ${HELPER} onto ${_eh_what}"
}

preflight() {
  step "preflight (target: ${TO}, install: ${NOITE_DIR}, project: ${PROJECT})"

  if [ -n "$WRAPPER" ]; then
    log "    wrapper: ${WRAPPER}"
    if grep -q "DOCKER_HOST" "$WRAPPER" 2>/dev/null; then
      die "wrapper pins DOCKER_HOST — engine switches go through the docker CLI context, never DOCKER_HOST"
    fi
  else
    log "    wrapper: none (docker compose ${FILES})"
  fi
  log "    current engine: ${CURRENT_ENGINE}"

  command -v python3 >/dev/null 2>&1 || die "python3 is required (smoke parses API JSON with it)"
  command -v curl >/dev/null 2>&1 || die "curl is required (rustfs loopback probe)"

  # AppArmor: Cello's kill/abort path needs it on the Podman plane. Fail on
  # a positively disabled host, warn when there is nothing to ask.
  # APPARMOR_FLAG_FILE overrides the sysfs flag (tests point it at a temp file).
  _aa_flag="${APPARMOR_FLAG_FILE:-/sys/module/apparmor/parameters/enabled}"
  if [ -f "$_aa_flag" ]; then
    if grep -q "^Y" "$_aa_flag" 2>/dev/null; then
      log "    apparmor: enabled"
    else
      die "AppArmor is disabled on this host — the Podman sandbox plane needs it"
    fi
  elif command -v aa-status >/dev/null 2>&1; then
    if aa-status --enabled >/dev/null 2>&1; then
      log "    apparmor: enabled"
    else
      die "AppArmor is disabled on this host — the Podman sandbox plane needs it"
    fi
  else
    warn "cannot tell whether AppArmor is enabled (no sysfs flag, no aa-status) — continuing"
  fi

  # Disk: room for a full second copy of the data volumes plus headroom.
  _pf_free_kb="$(df -Pk "$NOITE_DIR" | awk 'NR == 2 { print $4 }')"
  _pf_need_kb=2097152
  if [ "${_PF_NEED_KB_OVERRIDE:-}" != "" ]; then
    _pf_need_kb="$_PF_NEED_KB_OVERRIDE"
  fi
  if [ "$_pf_free_kb" -lt "$_pf_need_kb" ]; then
    die "only $((_pf_free_kb / 1024)) MB free on ${NOITE_DIR}; need $((_pf_need_kb / 1024)) MB for the second volume copy"
  fi
  log "    disk: $((_pf_free_kb / 1024)) MB free"

  # Source daemon answers, destination tooling is present.
  docker --context "$SRC_CTX" info >/dev/null 2>&1 || die "source engine ${SRC_ENGINE} does not answer (docker --context ${SRC_CTX} info)"
  log "    source engine ${SRC_ENGINE} answers"
  if [ "$TO" = podman ]; then
    if dry "ensure Podman + socket + ${DST_CTX} context"; then
      :
    else
      ensure_podman_host
      ensure_podman_context
      docker --context "$DST_CTX" info >/dev/null 2>&1 || die "destination engine ${DST_ENGINE} does not answer (docker --context ${DST_CTX} info)"
      log "    destination engine ${DST_ENGINE} answers via ${DST_CTX}"
    fi
  else
    command -v podman >/dev/null 2>&1 || warn "podman binary missing — the source stack cannot be inspected, continuing"
    use_context "$DST_CTX" || true
    docker --context "$DST_CTX" info >/dev/null 2>&1 || {
      warn "dockerd is not answering; trying to enable it"
      if dry "systemctl enable --now docker"; then
        :
      else
        systemctl enable --now docker.service docker.socket containerd.service >/dev/null 2>&1 || true
        docker --context "$DST_CTX" info >/dev/null 2>&1 || die "dockerd still does not answer"
      fi
    }
    log "    destination engine ${DST_ENGINE} answers"
  fi

  # Current stack healthy before anything stops.
  use_context "$SRC_CTX"
  _pf_why=""
  if _pf_why="$(ready_check "$SRC_ENGINE" 2>&1)"; then
    log "    stack healthy on ${SRC_ENGINE} (engine + relay)"
  else
    die "current stack is not healthy: ${_pf_why}"
  fi

  # No host ports: the rendered config must publish loopback-only or nothing
  # (tunnel installs publish none; rehearsal probes ride 127.0.0.1). The
  # render itself must succeed — an empty or failed config never passes
  # the guard vacuously.
  config_guarded
  log "    published ports: loopback-only or none"

  # Firewall interplay: the install's nftables fence must exist, and the
  # migration must leave it byte-identical (netavark adds its own tables
  # beside it; it must never replace the forward drop).
  if command -v nft >/dev/null 2>&1; then
    if nft list table inet noite_fw >/dev/null 2>&1; then
      nft list table inet noite_fw >"$STATE_DIR/fw-before.nft" 2>/dev/null || true
      log "    firewall: inet noite_fw present, snapshot saved"
    else
      warn "no inet noite_fw table — skipping the fence check"
    fi
  else
    warn "no nft binary — skipping the fence check"
  fi

  # Fresh backup through the existing backup path, before the stop.
  if [ "$SKIP_BACKUP" = 1 ]; then
    warn "skipping the backup preflight (--skip-backup)"
  else
    _pf_backup=""
    for _pf_cand in "$NOITE_DIR/ops/nightly-backup.sh" "$NOITE_DIR/ops/backup.sh" "$SCRIPT_DIR/backup.sh"; do
      if [ -x "$_pf_cand" ]; then
        _pf_backup="$_pf_cand"
        break
      fi
    done
    [ -n "$_pf_backup" ] || die "no backup path found (ops/nightly-backup.sh, ops/backup.sh, docker/backup.sh)"
    if dry "fresh backup via ${_pf_backup}"; then
      :
    else
      step "fresh backup via ${_pf_backup}"
      # The backup restarts the stack it stopped: hand it this install's
      # exact file set (absolute paths, so its own cd does not matter), or
      # a tunnel install would come back with the base file's publishes.
      # shellcheck disable=SC2086
      COMPOSE_FILES="$FILES" sh "$_pf_backup" || die "backup failed — refusing to migrate"
      log "    backup complete"
    fi
  fi
}

migrate() {
  step "stop the ${SRC_ENGINE} stack"
  use_context "$SRC_CTX"
  if dry "compose stop (${SRC_ENGINE})"; then
    :
  else
    # shellcheck disable=SC2086
    ncompose stop || die "cannot stop the ${SRC_ENGINE} stack"
    sleep 2
    if ncompose ps --format '{{.State}}' 2>/dev/null | grep -q -i running; then
      die "containers still running after stop — refusing to copy live volumes"
    fi
    log "    stopped"
  fi

  step "copy volumes ${SRC_ENGINE} -> ${DST_ENGINE}"
  if dry "copy project volumes to same-named ${DST_ENGINE} volumes (names, metadata, content verified; relay recreated empty)"; then
    :
  else
    ensure_helper "$DST_CTX" "$DST_ENGINE"
    _mig_vols="$(project_volumes "$SRC_CTX")"
    [ -n "$_mig_vols" ] || die "no ${PROJECT}_* volumes on ${SRC_ENGINE} — nothing to migrate"
    for _mig_vol in $_mig_vols; do
      # The relay volume holds only the runtime relay socket (never
      # archived — tar skips sockets), and the runner chowns and recreates
      # it on boot: migrate it as a fresh empty volume, never a copy.
      case "$_mig_vol" in
      *_noite-relay)
        log "    volume ${_mig_vol} (relay: recreate empty, not copied)"
        if dry "recreate empty ${_mig_vol} on ${DST_ENGINE}"; then
          continue
        fi
        docker --context "$DST_CTX" volume rm -f "$_mig_vol" >/dev/null 2>&1 || true
        docker --context "$DST_CTX" volume create "$_mig_vol" >/dev/null ||
          die "cannot create volume ${_mig_vol} on ${DST_ENGINE}"
        continue
        ;;
      esac
      copy_volume "$SRC_CTX" "$DST_CTX" "$_mig_vol" "$STATE_DIR"
    done
  fi
  DOWN_AT="$(date +%s)"

  step "switch .env to ${TO}"
  if dry "NOITE_ENGINE=${TO}, DOCKER_SOCKET=${DST_SOCKET} in .env"; then
    :
  else
    cp .env "$ENV_BACKUP" || die "cannot back up .env"
    log "    .env backed up to ${ENV_BACKUP}"
    env_set NOITE_ENGINE "$TO" .env
    env_set DOCKER_SOCKET "$DST_SOCKET" .env
    # load_env exported the old values into this shell, and compose
    # prefers the process environment over .env: export the new ones too,
    # or a rollback starts Docker with NOITE_ENGINE=podman.
    NOITE_ENGINE="$TO"
    DOCKER_SOCKET="$DST_SOCKET"
    export NOITE_ENGINE DOCKER_SOCKET
    # The runner reads the same file, so the new stack reports the new
    # engine in /ready without any other change.
    CURRENT_ENGINE="$TO"
  fi

  if [ "$TO" = podman ]; then
    # A stopped dockerd leaves its cello0/cello1 behind with Docker-era
    # addresses shadowing the Podman subnets: netavark then attaches cells
    # to the foreign bridge with no gateway, DNS or routed inbound (exec
    # keeps working). Stop dockerd (switch_units disables it later) and drop
    # the interfaces before anything on Podman can attach to them; netavark
    # rebuilds them clean on first sandbox use.
    step "release the Docker cello bridges"
    if dry "systemctl stop docker.socket docker.service; ip link del cello0 cello1"; then
      :
    else
      if docker --context "$DST_CTX" ps -q --filter label=cello.cell 2>/dev/null | grep -q .; then
        die "Podman already runs Cello cells — refusing to drop the cello bridges under them"
      fi
      systemctl stop docker.socket docker.service >/dev/null 2>&1 || warn "could not stop dockerd"
      drop_stale_cello_bridges
      log "    dockerd stopped, cello0/cello1 released"
    fi
  fi

  step "start the ${DST_ENGINE} stack"
  use_context "$DST_CTX"
  if dry "compose up -d (${DST_ENGINE}) + wait /ready"; then
    :
  else
    config_guarded
    # shellcheck disable=SC2086
    ncompose up -d || die "cannot start the ${DST_ENGINE} stack"
    wait_ready "$DST_ENGINE" "${READY_TIMEOUT_S:-600}" || {
      ncompose logs --tail=100 noite 2>/dev/null || true
      die "stack never became ready on ${DST_ENGINE}"
    }
    log "    /ready: engine ${DST_ENGINE}, relay true"
  fi
  UP_AT="$(date +%s)"
  if [ "$DRY_RUN" != 1 ]; then
    log "    downtime window: $((UP_AT - DOWN_AT)) s (stop -> /ready)"
  fi
}

smoke() {
  step "smoke on ${DST_ENGINE}"
  use_context "$DST_CTX"
  if dry "smoke: /ready, /v1/apps, first D1 tables read, first R2 listing, rustfs loopback"; then
    return 0
  fi
  _sm_token="$(env_get RUNNER_TOKEN)"
  [ -n "$_sm_token" ] || die "RUNNER_TOKEN is empty in .env — cannot smoke the API"
  _sm_ready="$(ready_body)" || die "no /ready answer after migration"
  printf '%s' "$_sm_ready" | grep -q "\"engineName\"[[:space:]]*:[[:space:]]*\"$DST_ENGINE\"" ||
    die "/ready engine is not ${DST_ENGINE}"
  printf '%s' "$_sm_ready" | grep -q '"relay"[[:space:]]*:[[:space:]]*true' ||
    die "/ready relay is not true"
  log "    /ready ok (engine ${DST_ENGINE}, relay true)"

  # HTTP routes + auth through the container: no published port needed.
  _sm_apps="$(ncompose exec -T noite curl -sS -m 15 -w '\n%{http_code}' -H "Authorization: Bearer $_sm_token" http://127.0.0.1:8080/v1/apps)" ||
    die "GET /v1/apps failed"
  _sm_code="$(printf '%s' "$_sm_apps" | tail -n 1)"
  _sm_apps_body="$(printf '%s' "$_sm_apps" | sed '$d')"
  [ "$_sm_code" = 200 ] || die "GET /v1/apps answered ${_sm_code}"
  printf '%s' "$_sm_apps_body" | python3 -c 'import json,sys; json.load(sys.stdin)' ||
    die "GET /v1/apps did not return JSON"
  log "    GET /v1/apps ok"

  # A D1 read and an R2 listing against the first app that binds them.
  # Bit-identical volumes already prove the data moved; this proves the new
  # engine serves it. No tenant D1/R2 at all: report, do not fail.
  _sm_found="$(printf '%s' "$_sm_apps_body" | python3 -c '
import json, sys
try:
    apps = json.load(sys.stdin)
except Exception:
    print("")
    raise SystemExit
ids = [a.get("id") for a in apps if isinstance(a, dict) and a.get("id")]
print(" ".join(ids[:5]))
' 2>/dev/null || true)"
  _sm_d1_ok=0
  _sm_r2_ok=0
  for _sm_id in $_sm_found; do
    _sm_inv="$(ncompose exec -T noite curl -sS -m 15 -H "Authorization: Bearer $_sm_token" "http://127.0.0.1:8080/v1/apps/$_sm_id/storage")" || continue
    _sm_d1="$(
      printf '%s' "$_sm_inv" | python3 -c '
import json, sys
try:
    items = json.load(sys.stdin)
except Exception:
    raise SystemExit
for i in items:
    if isinstance(i, dict) and i.get("kind") == "d1" and i.get("name"):
        print(i["name"])
        break
' 2>/dev/null || true
    )"
    _sm_r2="$(
      printf '%s' "$_sm_inv" | python3 -c '
import json, sys
try:
    items = json.load(sys.stdin)
except Exception:
    raise SystemExit
for i in items:
    if isinstance(i, dict) and i.get("kind") in ("r2", "bucket") and (i.get("name") or i.get("id")):
        print(i.get("name") or i.get("id"))
        break
' 2>/dev/null || true
    )"
    if [ -n "$_sm_d1" ] && [ "$_sm_d1_ok" = 0 ]; then
      if ncompose exec -T noite curl -sS -m 20 -H "Authorization: Bearer $_sm_token" \
        "http://127.0.0.1:8080/v1/apps/$_sm_id/storage/d1/$_sm_d1/tables" | grep -q '"tables"'; then
        log "    D1 read ok (app $_sm_id, db $_sm_d1)"
        _sm_d1_ok=1
      fi
    fi
    if [ -n "$_sm_r2" ] && [ "$_sm_r2_ok" = 0 ]; then
      _sm_code2="$(ncompose exec -T noite curl -sS -m 20 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $_sm_token" \
        "http://127.0.0.1:8080/v1/apps/$_sm_id/storage/r2/$_sm_r2")" || _sm_code2="000"
      if [ "$_sm_code2" = 200 ]; then
        log "    R2 listing ok (app $_sm_id, bucket $_sm_r2)"
        _sm_r2_ok=1
      fi
    fi
    if [ "$_sm_d1_ok" = 1 ] && [ "$_sm_r2_ok" = 1 ]; then
      break
    fi
  done
  if [ -z "$_sm_found" ]; then
    warn "no tenant apps — D1/R2 smoke skipped (volumes checksummed)"
  else
    [ "$_sm_d1_ok" = 1 ] || warn "no tenant D1 to read — D1 smoke skipped (volumes checksummed)"
    [ "$_sm_r2_ok" = 1 ] || warn "no tenant R2 to list — R2 smoke skipped (volumes checksummed)"
  fi

  # Bundled store answers on loopback (its healthcheck contract: connection,
  # not auth, is the signal).
  _sm_s3_code="$(curl -sS -m 10 -o /dev/null -w '%{http_code}' "http://127.0.0.1:${RUSTFS_API_PORT:-9000}/" 2>/dev/null || echo 000)"
  if [ "$_sm_s3_code" = 403 ] || [ "$_sm_s3_code" = 400 ]; then
    log "    rustfs loopback ok (${_sm_s3_code})"
  else
    warn "rustfs loopback answered ${_sm_s3_code} (want 403/400) — check the store"
  fi
}

firewall_after() {
  if [ ! -f "$STATE_DIR/fw-before.nft" ]; then
    return 0
  fi
  if dry "verify inet noite_fw unchanged, netavark tables beside it"; then
    return 0
  fi
  if ! nft list table inet noite_fw >"$STATE_DIR/fw-after.nft" 2>/dev/null; then
    die "inet noite_fw table is gone after the migration"
  fi
  if ! diff -q "$STATE_DIR/fw-before.nft" "$STATE_DIR/fw-after.nft" >/dev/null; then
    die "inet noite_fw changed during the migration — inspect before serving"
  fi
  log "    firewall: inet noite_fw byte-identical"
  nft list tables 2>/dev/null | while read -r _fw_line; do
    log "      table ${_fw_line}"
  done
}

switch_units() {
  if [ "$TO" = podman ]; then
    if dry "systemctl disable --now docker.service docker.socket containerd.service"; then
      return 0
    fi
    systemctl disable --now docker.service >/dev/null 2>&1 || warn "could not disable docker.service"
    systemctl disable --now docker.socket >/dev/null 2>&1 || warn "could not disable docker.socket"
    systemctl disable --now containerd.service >/dev/null 2>&1 || warn "could not disable containerd.service"
    log "    docker units disabled (packages + volumes kept for rollback)"
  else
    if dry "systemctl enable --now docker + disable podman.socket"; then
      return 0
    fi
    systemctl enable --now docker.service docker.socket containerd.service >/dev/null 2>&1 ||
      die "cannot re-enable dockerd"
    systemctl disable --now podman.socket >/dev/null 2>&1 || warn "could not disable podman.socket"
    log "    dockerd re-enabled, podman.socket disabled"
  fi
}

finalize() {
  [ "$TO" = podman ] || die "--finalize only goes with --to podman"
  _fz_why=""
  if ! _fz_why="$(ready_check podman 2>&1)"; then
    die "not finalizing: ${_fz_why}"
  fi
  if [ "$YES" != 1 ]; then
    printf 'finalize purges the Docker daemon packages and the stale Docker volumes. Rollback becomes IMPOSSIBLE. Continue? [y/N] '
    read -r _fz_ans </dev/tty || die "aborted"
    [ "$_fz_ans" = y ] || [ "$_fz_ans" = Y ] || die "aborted"
  fi
  if dry "compose down on docker, rm docker volumes, purge daemon packages"; then
    return 0
  fi
  step "finalize: remove the Docker side"
  docker --context default compose -p "$PROJECT" $FILES down --remove-orphans >/dev/null 2>&1 || true
  for _fz_vol in $(project_volumes default); do
    docker --context default volume rm -f "$_fz_vol" >/dev/null 2>&1 || warn "could not remove Docker volume ${_fz_vol}"
  done
  # Keep the CLI the Podman plane composes through: only the daemon side
  # goes (docker-ce, rootless extras, containerd), never docker-ce-cli or
  # the compose plugin.
  DEBIAN_FRONTEND=noninteractive apt-get purge -y -qq docker-ce docker-ce-rootless-extras containerd.io >/dev/null ||
    die "could not purge the Docker daemon packages"
  log "    finalized: dockerd purged, stale Docker volumes removed"
}

STATE_DIR=""
ENV_BACKUP=""
DOWN_AT=0
UP_AT=0

main() {
  if [ "$CURRENT_ENGINE" = "$TO" ] && [ "$FINALIZE" != 1 ]; then
    use_context "$DST_CTX" || true
    _al_why=""
    if _al_why="$(ready_check "$TO" 2>&1)"; then
      log "already on ${TO} and healthy — nothing to migrate"
      exit 0
    fi
    # Re-running the move here would copy the stale source volumes over
    # whatever the new engine has written since the switch.
    die "already on ${TO} but not healthy (${_al_why}): fix the ${TO} stack, or roll back with --to ${SRC_ENGINE}"
  fi

  if [ "$DRY_RUN" = 1 ]; then
    STATE_DIR="/tmp/noite-migrate-dryrun"
    mkdir -p "$STATE_DIR"
    chmod 700 "$STATE_DIR"
  else
    STATE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/noite-migrate-XXXXXX")"
    chmod 700 "$STATE_DIR"
  fi
  ENV_BACKUP="$STATE_DIR/.env.migrate-bak-$(date -u +%Y%m%dT%H%M%SZ)"
  if [ "$TO" = podman ]; then
    DST_SOCKET="${DOCKER_SOCKET_OVERRIDE:-/run/podman/podman.sock}"
  else
    DST_SOCKET="${DOCKER_SOCKET_OVERRIDE:-/var/run/docker.sock}"
  fi

  if [ "$FINALIZE" = 1 ]; then
    # Finalize is its own step after a settled move: it re-verifies the
    # live Podman stack and moves no volumes (a dry run only reports).
    use_context "$DST_CTX"
    finalize
    exit 0
  fi

  preflight
  migrate
  smoke
  firewall_after
  switch_units

  step "done: ${SRC_ENGINE} -> ${DST_ENGINE}"
  log "    .env backup: ${ENV_BACKUP} (pre-switch copy for reference; rollback rewrites the two engine keys itself)"
  if [ "$TO" = podman ]; then
    log "    rollback: sh $0 --to docker --dir ${NOITE_DIR}"
  else
    log "    forward again: sh $0 --to podman --dir ${NOITE_DIR}"
  fi
}

main "$@"
