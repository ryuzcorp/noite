#!/bin/sh
# Encrypted off-host backup of a Noite install (SPEC-V2 §9.3, gate 4).
#
#   make backup                 # → backups/<UTC stamp>/
#   make backup DEST=/srv/noite-backups/latest
#   sh docker/backup.sh backups/x --recipient age1ql3z7hj432v2jl2z8...
#
# What the archive holds (every volume age-encrypted to the operator's
# recipient; nothing secret ever lands in DEST plaintext):
#   noite-data.tar.age   the runner SQLite (apps, deploys, grants, env,
#                        rollback state), git mirrors + worktrees, builds,
#                        fleet working dirs, Caddy config + certificates,
#                        and the generated master.key when the install does
#                        not set NOITE_MASTER_KEY
#   rustfs-data.tar.age  the bundled bucket: `git/` bundles, `fleets/`
#                        production + preview Cello state, `runner/state/`
#                        snapshots
#   MANIFEST             plaintext metadata: format marker, stamp, project,
#                        bucket mode, recipient (public), per-tar plaintext
#                        hashes the restore cross-checks after decrypting
#   SHA256SUMS           checksums over the .age files + MANIFEST
#
# Off-host: DEST is portable — copy it to separate storage (same-host
# RustFS is not disaster recovery) and re-verify it there with
# `sha256sum -c SHA256SUMS` before trusting it.
#
# Escrow / re-issuance (no .env rides along): the operator keeps two small
# secrets OUTSIDE this archive, e.g. in a password manager —
#   1. the age IDENTITY matching --recipient (decryption; the recipient
#      public key alone cannot restore), and
#   2. when the install sets NOITE_MASTER_KEY, that value (it is not in
#      any volume); when unset, the generated master.key rides inside the
#      encrypted noite-data tar and needs no separate escrow.
# S3/API provider secrets live in the operator's own .env, likewise
# escrowed outside this archive. A blank-VPS restore needs the identity
# (--identity) plus, on NOITE_MASTER_KEY installs, the key value — the
# restore prints the exact reissue steps.
#
# With BYO S3 the bucket is not here, and this script refuses rather than
# archiving a partial install: version the provider bucket itself (a scoped
# S3 export is future work, not a silent skip).
#
# Token-free by construction: no RUNNER_TOKEN, no HTTP API. Consistency
# comes from the quiesced stopped-stack copy — a clean `stop` drains the
# runner (its stop budget flushes the final state snapshot) before any tar
# runs, the stack is verified stopped before the copy, and the archive is
# verified (decrypt-cross-checkable hashes, tar listing, SQLite header)
# after it. Plaintext tars exist only in a 0700 scratch dir that the EXIT
# trap removes; DEST never holds them.
# Downtime is the tar time.
set -eu
umask 077
cd "$(dirname "$0")/.."
# shellcheck source=docker/lib.sh
. "$(dirname "$0")/lib.sh"
# `.env` must not override the caller's choice: `make backup PROJECT=x`
# exports x, and load_env would set PROJECT from the file over it.
_PROJECT_ARG="${PROJECT:-}"
# Same for the tenancy input below: the multi overlay must follow the
# install the operator addressed.
_TENANCY_ARG="${NOITE_TENANCY:-}"
# Same for the store input below: whether the bundled rustfs is expected
# follows the addressed install, not the file.
_S3_ARG="${S3_ENDPOINT:-}"
# Same for the recipient: the caller's flag wins over the file.
_RECIPIENT_ARG="${NOITE_BACKUP_RECIPIENT:-}"
load_env
detect_engine
require_no_docker_host

usage() {
  echo "usage: sh docker/backup.sh [DEST] [--recipient age1...]"
  echo "  DEST         staging directory (default backups/<UTC stamp>)"
  echo "  --recipient  age recipient encrypting every volume tar (required;"
  echo "               or NOITE_BACKUP_RECIPIENT). Keep the matching identity"
  echo "               offline: without it the archive cannot be restored."
}

DEST=""
# The flag wins when given; otherwise the caller's environment (captured in
# _RECIPIENT_ARG before load_env) wins over `.env` — a public key is safe
# to keep there — which is the last resort, resolved below.
RECIPIENT="${_RECIPIENT_ARG:-}"
RECIPIENT_PENDING=0
for arg in "$@"; do
  if [ "$RECIPIENT_PENDING" = 1 ]; then
    RECIPIENT="$arg"
    RECIPIENT_PENDING=0
    continue
  fi
  case "$arg" in
  -h | --help)
    usage
    exit 0
    ;;
  --recipient)
    RECIPIENT_PENDING=1
    ;;
  --recipient=*)
    RECIPIENT="${arg#--recipient=}"
    ;;
  --*)
    echo "error: unknown flag '${arg}'" >&2
    usage >&2
    exit 1
    ;;
  *)
    if [ -n "$DEST" ]; then
      echo "error: one DEST only, got '${arg}'" >&2
      usage >&2
      exit 1
    fi
    DEST="$arg"
    ;;
  esac
done
if [ "$RECIPIENT_PENDING" = 1 ]; then
  echo "error: --recipient needs a value: --recipient age1..." >&2
  exit 1
fi
if [ -z "$DEST" ]; then
  DEST="backups/$(date -u +%Y%m%dT%H%M%SZ)"
fi
# Last resort: `.env` may carry the (public) recipient for `make backup`
# runs, where no flag reaches this script.
if [ -z "$RECIPIENT" ]; then
  RECIPIENT="${NOITE_BACKUP_RECIPIENT:-}"
fi
if [ -z "$RECIPIENT" ]; then
  echo "error: no age recipient — pass --recipient age1... (or set NOITE_BACKUP_RECIPIENT)." >&2
  echo "  Generate one offline: age-keygen -o noite-backup-key.txt" >&2
  echo "  Refusing to write an unencrypted portable archive." >&2
  exit 1
fi

# The caller wins over `.env` here too, mirroring PROJECT: the multi
# overlay must follow the install the operator addressed, not the file.
NOITE_TENANCY="${_TENANCY_ARG:-${NOITE_TENANCY:-}}"
# Whether the bundled store is expected (see project_running below) follows
# the addressed install too: the caller wins over `.env`, mirroring PROJECT.
S3_ENDPOINT="${_S3_ARG:-${S3_ENDPOINT:-}}"
# Same project the Makefile drives: `make backup PROJECT=x` sets PROJECT,
# a direct run follows `PROJECT`/`COMPOSE_PROJECT_NAME` from .env
# (compose.yaml's `name:` default interpolates the same variable), else the
# default install.
PROJECT="${_PROJECT_ARG:-${PROJECT:-${COMPOSE_PROJECT_NAME:-noite}}}"
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"

# The file set the Makefile drives, so the restart converges the SAME stack
# that was stopped: under `make` it arrives in the environment (the Makefile
# already applied its multi rule); a direct run computes it with the same
# rule from lib.sh. Restarting a multi install with only the base file would
# recreate the edge without its multi mounts.
if [ -z "${COMPOSE_FILES:-}" ]; then
  COMPOSE_FILES="-f docker/compose.yaml"
  if is_multi_tenancy; then
    COMPOSE_FILES="$COMPOSE_FILES -f docker/compose.multi.yaml"
  fi
  # Tunnel installs (compose.tunnel.yaml) publish no host ports: restarting
  # without the overlay would recreate the edge with the base file's public
  # publishes. Absent in the repo; an install keeps it beside compose.yaml.
  if [ -f docker/compose.tunnel.yaml ]; then
    COMPOSE_FILES="$COMPOSE_FILES -f docker/compose.tunnel.yaml"
  elif [ -f compose.tunnel.yaml ]; then
    COMPOSE_FILES="$COMPOSE_FILES -f compose.tunnel.yaml"
  fi
fi

# This project's compose, always with -p: compose.yaml's `name:` is only a
# default and must never decide which stack gets stopped.
ce() {
  # shellcheck disable=SC2086
  $COMPOSE -p "$PROJECT" $COMPOSE_FILES "$@"
}

# `timeout` can only exec a program, never the `ce` function (it would exit
# 127 and leave the stack down), so the restart spells the command out. A
# host without coreutils `timeout` still restarts — without a time limit —
# instead of skipping the restart with a 127.
# (Kept identical in backup.sh and restore.sh on purpose — keep the two
# copies in sync. Sharing via lib.sh would churn both callers' covered
# restart paths for no behaviour gain.)
run_with_timeout() {
  secs="$1"
  shift
  if command -v timeout >/dev/null 2>&1; then
    timeout "$secs" "$@"
  else
    echo "note: 'timeout' is not installed — restarting without a time limit" >&2
    "$@"
  fi
}

# The stack is up only when the edge (`noite`) runs and every container of
# this project is `running`: a live dependency alone (rustfs) is not a stack,
# and only `running` counts as up because engines name the down states
# differently (podman also reports `initialized`, `stopped`, `configured`).
# Raw engine `ps`, once per engine's compose labels (`compose ps` output
# differs between them).
# The bundled store is required whenever the install expects it: `noite`
# declares rustfs `required: false`, so a failed `up -d` that leaves only
# the edge running would otherwise pass. Container existence cannot decide:
# `down --remove-orphans` deletes every container, so an `up` that dies
# before creating rustfs leaves nothing to query. What decides is
# configuration: the default S3_ENDPOINT is the bundled store
# (`http://rustfs:9000`, the runner and compose.yaml default); a BYO-S3
# install points S3_ENDPOINT elsewhere and scales rustfs to zero. When the
# store is expected, a missing rustfs container counts as down, not absent.
# (Kept identical in backup.sh and restore.sh on purpose — keep the two
# copies in sync. Sharing via lib.sh would churn both callers' covered
# restart paths for no behaviour gain.)
project_running() {
  states=""
  edge=""
  store=""
  for label in com.docker.compose io.podman.compose; do
    states="$states $("$CLI" ps -a --filter "label=${label}.project=${PROJECT}" --format '{{.State}}' 2>/dev/null || true)"
    edge="$edge $("$CLI" ps -a --filter "label=${label}.project=${PROJECT}" --filter "label=${label}.service=noite" --format '{{.State}}' 2>/dev/null || true)"
    store="$store $("$CLI" ps -a --filter "label=${label}.project=${PROJECT}" --filter "label=${label}.service=rustfs" --format '{{.State}}' 2>/dev/null || true)"
  done
  states="$(printf '%s' "$states" | tr ' ' '\n' | grep -v '^$' || true)"
  [ -n "$states" ] || return 1
  printf '%s' "$edge" | tr ' ' '\n' | grep -qx 'running' || return 1
  ! printf '%s\n' "$states" | grep -qvx 'running' || return 1
  store="$(printf '%s' "$store" | tr ' ' '\n' | grep -v '^$' || true)"
  case "${S3_ENDPOINT:-http://rustfs:9000}" in
  http://rustfs:9000 | http://rustfs:9000/)
    [ -n "$store" ] || return 1
    ! printf '%s\n' "$store" | grep -qvx 'running'
    ;;
  esac
}

# The inverse probe: no container of this project may still be `running`.
# The tar below must read quiesced volumes — a live writer during the copy
# is not a consistent backup.
project_stopped() {
  states=""
  for label in com.docker.compose io.podman.compose; do
    states="$states $("$CLI" ps --filter "label=${label}.project=${PROJECT}" --format '{{.State}}' 2>/dev/null || true)"
  done
  states="$(printf '%s' "$states" | tr ' ' '\n' | grep -v '^$' || true)"
  [ -z "$states" ] && return 0
  ! printf '%s\n' "$states" | grep -qx 'running'
}

# Set to 1 just before `ce stop`: the trap below restarts only a stack this
# script may have stopped, never a project it never touched. Setting it
# before the stop (not after) leaves no window where a signal lands on a
# stopped stack with the flag still 0; a restart of a stack that never
# stopped is a no-op `up -d`.
STOPPED=0
# Set to 1 when the restart was attempted but the stack is still down: the
# trap turns the run red instead of printing a success line over a dead edge.
UP_FAILED=0
# Plaintext tars live here only, 0700, and the EXIT trap removes the whole
# directory — DEST must never hold them.
SCRATCH=""

cleanup_scratch() {
  if [ -n "${SCRATCH:-}" ] && [ -d "${SCRATCH:-}" ]; then
    rm -rf "${SCRATCH}"
  fi
}

# The stack is restarted by trap, never inline: anything after `ce stop`
# (a tar error, a full disk, a daemon hiccup) aborts the script under
# `set -e`, and the edge must come back regardless of which step failed.
restart_stack() {
  [ "$STOPPED" = 1 ] || return 0
  echo "==> start the stack again"
  # shellcheck disable=SC2086
  if run_with_timeout 300 $COMPOSE -p "$PROJECT" $COMPOSE_FILES up -d; then
    return 0
  fi
  # `up` sometimes reports failure (or wedges past the timeout) after the
  # containers are already up: only fail when the stack is actually down.
  if project_running; then
    echo "note: the restart reported failure, but every container is running — run 'make doctor' to verify"
    return 0
  fi
  echo "error: the automatic restart failed — start the stack with 'make up PROJECT=${PROJECT}', then run 'make doctor'" >&2
  UP_FAILED=1
}

# EXIT covers every `set -e` abort as well as the clean path: scratch goes
# first (plaintext must not survive), then the restart runs, then a failed
# backup (or a failed restart) exits nonzero, and only a clean verified
# backup that restarted prints the success lines.
trap 'status=$?; cleanup_scratch; restart_stack; if [ "$UP_FAILED" = 1 ]; then exit 1; fi; [ "$status" = 0 ] || exit "$status"; echo; echo "encrypted backup complete: ${DEST}"; echo "  restore it with: NOITE_BACKUP_IDENTITY=<key-file> make restore FROM=${DEST}"; echo "  off-host: this directory is portable but stays encrypted — copy it to separate storage (same-host RustFS is not disaster recovery):"; echo "    rsync -a ${DEST}/ user@host:/srv/noite-backups/"; echo "  (re-verify the copy there: sha256sum -c SHA256SUMS; after a restore run make doctor)"' EXIT
# Neither dash nor bash runs the EXIT trap on an uncaught fatal signal, so
# Ctrl-C or a CI/orchestrator timeout after `ce stop` would leave the stack
# down silently. Route both through `exit`, which runs the trap above with
# the conventional signal status.
trap 'exit 130' INT
trap 'exit 143' TERM

# Any image with `tar` will do; prefer the Noite image already on this host.
pick_tar_image tar "run 'make up' first, or set NOITE_BACKUP_IMAGE=<image with tar>."

case "$DEST" in
/*) DEST_DIR="$DEST" ;;
*) DEST_DIR="$(pwd)/${DEST}" ;;
esac
# Secrets pass through here only encrypted (age recipient below): 0700
# fresh, or refuse a shared directory rather than filling it.
require_private_dir "$DEST_DIR"

# age(1) is the only encryption this script speaks: fail closed when it is
# missing rather than writing plaintext. Install: `apt-get install age`.
if ! command -v age >/dev/null 2>&1; then
  echo "error: age(1) is not installed — refusing to write an unencrypted portable archive." >&2
  echo "  Install it (Debian/Ubuntu: apt-get install age) and retry." >&2
  exit 1
fi
# The recipient must actually encrypt before the stop takes the stack down:
# an empty probe proves the recipient parses and age runs, with no stack
# touched when it does not.
if ! printf '' | age --encrypt --recipient "$RECIPIENT" --output /dev/null; then
  echo "error: age rejected the recipient — refusing to back up to an unrestorable archive." >&2
  exit 1
fi

# The bucket decides the volume set — before the stop, so a refusal never
# takes the stack down. An external (BYO S3) bucket is not in any volume:
# archiving without it would be a partial backup that restores an empty
# fleet, so refuse and say where the bytes really are.
case "${S3_ENDPOINT:-http://rustfs:9000}" in
http://rustfs:9000 | http://rustfs:9000/ | "")
  BUCKET_MODE="bundled"
  VOLUMES="noite-data rustfs-data"
  ;;
*)
  echo "error: S3_ENDPOINT points at an external bucket (${S3_ENDPOINT}), which no volume holds." >&2
  echo "  A volume archive would silently miss every fleet, git bundle, and snapshot." >&2
  echo "  Version the provider bucket itself; a scoped S3 export is not implemented yet." >&2
  exit 1
  ;;
esac
# Both volumes must exist: a missing one is the same partial archive as an
# external bucket, refused for the same reason before anything stops.
for vol in $VOLUMES; do
  if ! "$ENGINE" volume inspect "${PROJECT}_${vol}" >/dev/null 2>&1; then
    echo "error: volume ${PROJECT}_${vol} does not exist — refusing a partial backup." >&2
    echo "  Start the stack first ('make up PROJECT=${PROJECT}'), then retry." >&2
    exit 1
  fi
done

# Private scratch for plaintext tars: 0700, removed by the EXIT trap even
# when a later step aborts. Only .age files ever reach DEST.
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/noite-backup-XXXXXX")"
chmod 700 "$SCRATCH"

echo "==> stop the stack for a consistent copy (downtime = the tar)"
echo "    project ${PROJECT} (token-free: no API call, no RUNNER_TOKEN)"
# From here on the EXIT trap owns the restart: it runs even when a later
# step aborts the script under `set -e` or a signal ends it.
STOPPED=1
ce stop
# The copy below is only consistent quiesced: prove nothing of this project
# is still running before reading its volumes.
if ! project_stopped; then
  echo "error: project ${PROJECT} still has running containers after 'stop' — refusing to tar a live database." >&2
  echo "  Stop it fully first, then retry." >&2
  exit 1
fi

echo "==> tar volumes into private scratch"
for vol in $VOLUMES; do
  name="${PROJECT}_${vol}"
  # The helper runs as root with a default umask, so the tar is root-owned:
  # force 0600 inside the helper (umask for creation, chmod for a pre-
  # existing archive, which tar truncates in place without touching its
  # mode). No host-side chmod: the invoking user may not own the file, and
  # an EPERM there would abort after the stack is already stopped.
  "$ENGINE" run --rm --entrypoint sh \
    -v "${name}:/vol:ro" \
    -v "${SCRATCH}:/out:z" \
    "$HELPER" -c "umask 077; tar -cf /out/${vol}.tar -C /vol . && chmod 600 /out/${vol}.tar"
  echo "    ${vol}.tar (scratch)"
done

echo "==> verify the plaintext tars (checksums, tar listing, SQLite header)"
# A checksum proves the bytes did not change; a listing proves tar can still
# read them back. Both must pass before encryption.
for _tar in "${SCRATCH}"/*.tar; do
  [ -f "$_tar" ] || continue
  tar -tf "$_tar" >/dev/null
  echo "    $(basename "$_tar"): listing ok"
done
# The database volume is the one file a restore cannot do without, and the
# header magic is cheap proof the SQLite file survived the round trip
# intact. A custom NOITE_DB may live elsewhere in the volume: then there is
# nothing to check, and the listing above is the validation.
if tar -tf "${SCRATCH}/noite-data.tar" 2>/dev/null | grep -qx './noite.sqlite'; then
  magic="$(tar -xOf "${SCRATCH}/noite-data.tar" ./noite.sqlite 2>/dev/null | head -c 16 | od -An -tx1 | tr -d ' \n')"
  if [ "$magic" = "53514c69746520666f726d6174203300" ]; then
    echo "    noite.sqlite: SQLite header ok"
  else
    echo "error: noite-data.tar holds ./noite.sqlite with a bad SQLite header — the database copy is corrupt" >&2
    exit 1
  fi
else
  echo "    warning: no ./noite.sqlite in noite-data.tar (custom NOITE_DB?) — SQLite header not validated" >&2
fi
for vol in $VOLUMES; do
  if [ ! -f "${SCRATCH}/${vol}.tar" ]; then
    echo "error: scratch has no ${vol}.tar — refusing to call this a backup" >&2
    exit 1
  fi
done

# Presence only, never the value: with NOITE_MASTER_KEY set, the operator
# must escrow that value separately (it is in neither the volumes nor this
# archive); without it, the generated master.key rides inside the encrypted
# noite-data tar and needs no separate escrow.
if [ -n "${NOITE_MASTER_KEY:-}" ]; then
  MASTER_KEY_MODE="env"
else
  MASTER_KEY_MODE="file-in-volume"
fi

echo "==> encrypt every volume tar to ${DEST} (recipient: ${RECIPIENT})"
for vol in $VOLUMES; do
  age --encrypt --recipient "$RECIPIENT" \
    --output "${DEST_DIR}/${vol}.tar.age" "${SCRATCH}/${vol}.tar"
  chmod 600 "${DEST_DIR}/${vol}.tar.age"
  echo "    ${vol}.tar.age"
done

if command -v sha256sum >/dev/null 2>&1; then
  SUM="sha256sum"
elif command -v shasum >/dev/null 2>&1; then
  SUM="shasum -a 256"
else
  echo "error: neither sha256sum nor shasum is available — install coreutils before backing up" >&2
  exit 1
fi
# Per-tar plaintext hashes the restore cross-checks after decrypting: a
# corrupt download that still decrypts (or a wrong-plaintext mix-up) fails
# there instead of unpacking bad bytes over live volumes.
{
  echo "noite backup v3"
  echo "created: ${STAMP}"
  echo "project: ${PROJECT}"
  echo "bucket: ${BUCKET_MODE}"
  echo "encrypted: age"
  echo "recipient: ${RECIPIENT}"
  echo "master_key: ${MASTER_KEY_MODE}"
  echo "image: ${NOITE_IMAGE:-noite:local}"
  echo "volumes: ${VOLUMES}"
  echo "git: $(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
  # shellcheck disable=SC2086
  for _tar in ${VOLUMES}; do
    echo "plaintext-sha256 ${_tar}.tar=$($SUM "${SCRATCH}/${_tar}.tar" | cut -d' ' -f1)"
  done
  echo "restore: NOITE_BACKUP_IDENTITY=<age-key-file> make restore FROM=${DEST}"
} >"${DEST_DIR}/MANIFEST"

# Checksums over exactly the published files, so the operator (or the
# off-host copy) can distrust the network instead of us. Host tools on
# purpose: the archive is plain files in DEST, and the operator re-verifies
# with the same commands.
# shellcheck disable=SC2086
(cd "$DEST_DIR" && $SUM -- *.tar.age MANIFEST | sort -k2 >SHA256SUMS)

echo "==> verify the published archive (checksums over .age files)"
# The sums file is what a restore reads: verify through it, not past it.
# shellcheck disable=SC2086
(cd "$DEST_DIR" && $SUM -c SHA256SUMS)
# DEST must hold encrypted archives only: plaintext tars never leave the
# scratch dir, which the EXIT trap removes even on failure.
for _plain in "${DEST_DIR}"/*.tar; do
  [ -f "$_plain" ] || continue
  case "$_plain" in
  *.tar.age) continue ;;
  *)
    echo "error: plaintext archive in DEST: $(basename "$_plain") — refusing to publish it" >&2
    exit 1
    ;;
  esac
done

# The restart, the scratch cleanup, and the success lines run in the EXIT
# trap above, after this last step: a tar, checksum, listing, header, or
# encryption failure still restarts the stack and wipes scratch, and a
# failed run never prints "backup complete" over a dead edge.
