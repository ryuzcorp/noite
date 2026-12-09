#!/bin/sh
# Restore a Noite install from an encrypted `make backup` archive (format
# v3: age-encrypted volume tars + MANIFEST + SHA256SUMS), local or copied
# off-host.
#
#   NOITE_BACKUP_IDENTITY=~/.noite-backup-key.txt make restore FROM=backups/20261204T000000Z
#   sh docker/restore.sh backups/x --identity ~/.noite-backup-key.txt
#
# This REPLACES the current volumes: the stack is stopped, every volume in
# the archive is removed, re-created empty, unpacked, and the stack starts
# again. Anything written since the backup is gone, which is the point — but
# check twice before running it on a live install.
#
# Fail closed, before the stop: the archive must be a v3 encrypted backup
# (plaintext v1/v2 archives are refused — use the matching older script for
# those), carry SHA256SUMS (no checksum, no restore), pass checksum
# verification, decrypt with the given identity, and pass member policy on
# every decrypted tar — no absolute paths, no `..` components, no
# symlink/hardlink targets escaping the volume — plus a plaintext-hash
# cross-check against MANIFEST. A failed check refuses without touching the
# live stack.
#
# Operator secrets are reissued, not restored: this format never carries
# `.env`. When the archive records `master_key: env`, the target host must
# already provide the escrowed NOITE_MASTER_KEY (the restore refuses without
# it); when it records `file-in-volume`, the generated key rode inside the
# encrypted database tar. The age identity itself always arrives via
# --identity (or NOITE_BACKUP_IDENTITY), never from a file in the archive.
set -eu
cd "$(dirname "$0")/.."
# shellcheck source=docker/lib.sh
. "$(dirname "$0")/lib.sh"
# `.env` must not override the caller's choice: `make restore PROJECT=x`
# exports x, and load_env would set PROJECT from the file over it.
_PROJECT_ARG="${PROJECT:-}"
# Same for the tenancy inputs below: the multi overlay must follow the
# install the operator addressed.
_TENANCY_ARG="${NOITE_TENANCY:-}"
# Same for the store input below: whether project_running expects the
# bundled rustfs must follow the addressed install, not the file.
_S3_ARG="${S3_ENDPOINT:-}"
# The identity is a secret: the caller's flag or exported value wins, and it
# is never read from a file in the archive.
_IDENTITY_ARG="${NOITE_BACKUP_IDENTITY:-}"
load_env
detect_engine
require_no_docker_host

usage() {
  echo "usage: sh docker/restore.sh FROM [--identity <key-file>]"
  echo "  FROM        backup directory (v3 encrypted archive)"
  echo "  --identity  age identity decrypting the volume tars (required;"
  echo "              or NOITE_BACKUP_IDENTITY). Never comes from the archive."
}

FROM_POS=""
IDENTITY="${_IDENTITY_ARG:-}"
IDENTITY_PENDING=0
for arg in "$@"; do
  if [ "$IDENTITY_PENDING" = 1 ]; then
    IDENTITY="$arg"
    IDENTITY_PENDING=0
    continue
  fi
  case "$arg" in
  -h | --help)
    usage
    exit 0
    ;;
  --identity)
    IDENTITY_PENDING=1
    ;;
  --identity=*)
    IDENTITY="${arg#--identity=}"
    ;;
  --*)
    echo "error: unknown flag '${arg}'" >&2
    usage >&2
    exit 1
    ;;
  *)
    if [ -n "$FROM_POS" ]; then
      echo "error: one FROM only, got '${arg}'" >&2
      usage >&2
      exit 1
    fi
    FROM_POS="$arg"
    ;;
  esac
done
if [ "$IDENTITY_PENDING" = 1 ]; then
  echo "error: --identity needs a value: --identity <key-file>" >&2
  exit 1
fi
# FROM is the first positional (flags may precede it); the identity never
# comes from the archive — flag first, then the target host environment.
FROM="${FROM_POS:-}"
if [ -z "$IDENTITY" ]; then
  IDENTITY="${NOITE_BACKUP_IDENTITY:-}"
fi
if [ -z "$IDENTITY" ]; then
  echo "error: no age identity — pass --identity <key-file> (or set NOITE_BACKUP_IDENTITY)." >&2
  echo "  The identity is the key age-keygen wrote when the backup recipient was made;" >&2
  echo "  the recipient public key alone cannot decrypt. Refusing to continue blind." >&2
  exit 1
fi
# A relative path is resolved against the repo (the default destination); an
# absolute one is used as given. Always quoted at every use: a spaced FROM
# must not word-split (the Makefile quotes "$(FROM)" too), and the value
# never reaches a shell except as a single quoted word.
case "$FROM" in
"" | /*) FROM_DIR="$FROM" ;;
*) FROM_DIR="$(pwd)/${FROM}" ;;
esac
if [ -z "$FROM" ] || [ ! -d "$FROM_DIR" ]; then
  echo "usage: NOITE_BACKUP_IDENTITY=<key-file> make restore FROM=<backup directory>"
  echo "  e.g. NOITE_BACKUP_IDENTITY=~/.noite-backup-key.txt make restore FROM=backups/20261204T000000Z"
  exit 1
fi
if [ ! -f "${FROM_DIR}/MANIFEST" ]; then
  echo "error: ${FROM_DIR} has no MANIFEST — is it a 'make backup' directory?"
  exit 1
fi
# Fail closed on the format: only v3 encrypted archives restore here.
# Plaintext v1/v2 archives are refused outright — they predate checksums
# and encryption, so "verifying" them would be theater.
if ! grep -qx 'noite backup v3' "${FROM_DIR}/MANIFEST" 2>/dev/null; then
  echo "error: ${FROM_DIR}/MANIFEST is not a v3 encrypted backup — refusing." >&2
  echo "  This restore handles age-encrypted v3 archives only." >&2
  exit 1
fi
if ! grep -qx 'bucket: bundled' "${FROM_DIR}/MANIFEST" 2>/dev/null; then
  echo "error: ${FROM_DIR} does not record a bundled bucket — refusing." >&2
  exit 1
fi
if ! grep -qx 'encrypted: age' "${FROM_DIR}/MANIFEST" 2>/dev/null; then
  echo "error: ${FROM_DIR} does not record age encryption — refusing." >&2
  exit 1
fi
# The new format publishes .tar.age files only: a plaintext .tar (or a
# stray operator `env` copy — v3 never ships one) in the directory is a
# mixed archive, refused rather than half-trusted.
for _plain in "${FROM_DIR}"/*.tar; do
  [ -f "$_plain" ] || continue
  echo "error: refusing mixed archive: '${_plain}' is plaintext (v3 carries .tar.age only)." >&2
  exit 1
done
if [ -f "${FROM_DIR}/env" ]; then
  echo "error: refusing mixed archive: '${FROM_DIR}/env' is not part of the v3 format." >&2
  echo "  Operator config is reissued from escrow, never restored from the archive." >&2
  exit 1
fi
# The runner database is the one file a restore cannot do without: an
# archive that lost it (partial copy, wrong directory) restores an empty
# shell over live data, so refuse it outright.
if [ ! -f "${FROM_DIR}/noite-data.tar.age" ]; then
  echo "error: ${FROM_DIR} has no noite-data.tar.age — the runner database is missing; refusing a partial restore." >&2
  echo "  Re-copy the full backup directory (.age files + MANIFEST + SHA256SUMS) and retry." >&2
  exit 1
fi
# Checksums are mandatory in v3: no sums file, no restore. There is no
# pre-checksum compatibility path — fail closed.
if [ ! -f "${FROM_DIR}/SHA256SUMS" ]; then
  echo "error: ${FROM_DIR} has no SHA256SUMS — refusing to restore an unverified archive." >&2
  exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
  SUM="sha256sum"
elif command -v shasum >/dev/null 2>&1; then
  SUM="shasum -a 256"
else
  echo "error: neither sha256sum nor shasum is available — install coreutils before restoring" >&2
  exit 1
fi
if ! command -v age >/dev/null 2>&1; then
  echo "error: age(1) is not installed — refusing to proceed without decryption." >&2
  echo "  Install it (Debian/Ubuntu: apt-get install age) and retry." >&2
  exit 1
fi
if [ ! -f "$IDENTITY" ]; then
  echo "error: identity file '${IDENTITY}' does not exist — refusing to continue blind." >&2
  exit 1
fi

# Same project the Makefile drives (`make restore PROJECT=x`); a direct run
# follows COMPOSE_PROJECT_NAME, else the default install. Always `-p`: the
# target volumes below are named `<project>_<volume>`, so the stack that is
# stopped must be the one the volumes belong to. The caller wins over `.env`
# here, mirroring backup.sh.
PROJECT="${_PROJECT_ARG:-${PROJECT:-${COMPOSE_PROJECT_NAME:-noite}}}"
NOITE_TENANCY="${_TENANCY_ARG:-${NOITE_TENANCY:-}}"
BASE_DOMAIN="${BASE_DOMAIN:-}"
# Whether the bundled store is expected (see project_running below) follows
# the addressed install too: the caller wins over `.env`, mirroring PROJECT.
S3_ENDPOINT="${_S3_ARG:-${S3_ENDPOINT:-}}"

# A bundled-bucket archive restores bundled volumes: a target pointed at an
# external bucket would serve live traffic from a different store than the
# one just restored, so refuse the mix.
case "${S3_ENDPOINT:-http://rustfs:9000}" in
http://rustfs:9000 | http://rustfs:9000/ | "") ;;
*)
  echo "error: target S3_ENDPOINT points at an external bucket (${S3_ENDPOINT})," >&2
  echo "  but this archive carries the bundled bucket. Refusing the mix." >&2
  exit 1
  ;;
esac

# When the archive's key rode in NOITE_MASTER_KEY, the target host must
# provide the escrowed value before anything stops: booting the restored
# database under a fresh generated key would strand every sealed row.
if grep -qx 'master_key: env' "${FROM_DIR}/MANIFEST" 2>/dev/null; then
  if [ -z "${NOITE_MASTER_KEY:-}" ]; then
    echo "error: this archive records master_key: env — the target host must provide the escrowed NOITE_MASTER_KEY first." >&2
    echo "  Set it in ./.env (or export it), then retry. Without it the restored database cannot unseal." >&2
    exit 1
  fi
fi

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
# (Duplicated from backup.sh on purpose: sharing it via lib.sh would mean
# editing backup.sh, and its restart path is covered by its own tests.)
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

# Reject one member name that could write outside the volume on unpack:
# absolute paths and any `..` path component. (Filenames with embedded
# newlines defeat line parsing; our archives never contain them, and the
# checksum + provenance checks above are the outer layers.)
bad_name() {
  case "/$1/" in
  //* | */../*) return 0 ;;
  esac
  return 1
}

# Reject one symlink/hardlink target that resolves outside the volume:
# absolute targets and any `..` component. In-volume relative links are
# the archive's own business (checksummed, operator-provenance) and pass.
bad_link() {
  case "$1" in
  "") return 0 ;;
  esac
  case "/$1/" in
  //* | */../*) return 0 ;;
  esac
  return 1
}

# Member policy for one decrypted tar: every name and every link target
# must stay inside the volume. Runs BEFORE the stop; anything it rejects
# refuses the whole restore.
check_members() {
  _tar="$1"
  # Listing proves the archive is still readable tar, and feeds the name
  # check below.
  _names="$(tar -tf "$_tar" 2>/dev/null)" || {
    echo "error: '$(basename "$_tar")' is not a readable tar archive — refusing a corrupt copy." >&2
    return 1
  }
  while IFS= read -r _name; do
    [ -n "$_name" ] || continue
    if bad_name "$_name"; then
      echo "error: refusing archive member '${_name}': absolute or dot-dot paths cannot unpack." >&2
      return 1
    fi
  done <<EOF
$_names
EOF
  # Link targets via a file, not a pipe: a piped while loop runs in a
  # subshell, where `return` would exit the subshell instead of refusing.
  tar --numeric-owner -tvf "$_tar" 2>/dev/null >"${SCRATCH}/.listing" || {
    echo "error: '$(basename "$_tar")' is not a readable tar archive — refusing a corrupt copy." >&2
    return 1
  }
  while IFS= read -r _line; do
    case "$_line" in
    l* | h*)
      _tgt="$(printf '%s' "$_line" | sed -n 's/.* \(->\|link to\) //p')"
      if bad_link "$_tgt"; then
        echo "error: refusing link '${_line}': link targets must stay inside the volume." >&2
        return 1
      fi
      ;;
    esac
  done <"${SCRATCH}/.listing"
  rm -f "${SCRATCH}/.listing"
}

# Set to 1 just before the stop: the trap below restarts only a stack this
# script may have stopped, never a project it never touched. Setting it before
# the stop (not after) leaves no window where a signal lands on a stopped
# stack with the flag still 0; a restart of a stack that never stopped is a
# no-op `up -d`.
STOPPED=0
# Set to 1 when the restart was attempted but the stack is still down: the
# trap turns the run red instead of printing a success line over a dead edge.
UP_FAILED=0
# Decrypted tars live here only, 0700, and the EXIT trap removes the whole
# directory.
SCRATCH=""

cleanup_scratch() {
  if [ -n "${SCRATCH:-}" ] && [ -d "${SCRATCH:-}" ]; then
    rm -rf "${SCRATCH}"
  fi
}

# The stack is restarted by trap, never inline: anything after the stop
# (a bad archive, a tar error, a missing volume) aborts the script under
# `set -e`, and the edge must come back regardless of which step failed.
# Restarting is still right when the volumes were already partially
# overwritten: the alternative is a stopped stack AND a half-restored one,
# while a restarted stack at least serves the restored rows (and the
# operator can re-run the restore once the archive is fixed).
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
# first (decrypted bytes must not survive), then the restart runs, then a
# failed restore (or a failed restart) exits nonzero, and only a clean
# restore that restarted prints the success lines.
trap 'status=$?; cleanup_scratch; restart_stack; if [ "$UP_FAILED" = 1 ]; then exit 1; fi; [ "$status" = 0 ] || exit "$status"; echo; echo "restored. Verify with make doctor, then check an app in the UI."; echo "  gate-4 checklist: grants (project access still scoped), production URL, rollback state, and one app deploy end to end."' EXIT
# Neither dash nor bash runs the EXIT trap on an uncaught fatal signal, so
# Ctrl-C or a CI/orchestrator timeout after the stop would leave the stack
# down silently. Route both through `exit`, which runs the trap above with
# the conventional signal status.
trap 'exit 130' INT
trap 'exit 143' TERM

pick_tar_image untar "set NOITE_BACKUP_IMAGE=<image with tar>."

echo "==> verifying ${FROM}"
cat "${FROM_DIR}/MANIFEST"
echo
# Checksums over the published files first: nothing below trusts a byte
# the sums file does not vouch for.
# shellcheck disable=SC2086
(cd "${FROM_DIR}" && $SUM -c SHA256SUMS)

# Private scratch for decrypted tars: 0700, removed by the EXIT trap even
# when a later step aborts.
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/noite-restore-XXXXXX")"
chmod 700 "$SCRATCH"

echo "==> decrypt and validate every archive (members + plaintext hashes)"
for _age in "${FROM_DIR}"/*.tar.age; do
  [ -f "$_age" ] || continue
  _vol="$(basename "$_age" .tar.age)"
  # The name is interpolated into paths below (never a shell): only plain
  # volume characters may pass, so a hostile or stray filename cannot
  # address an unrelated file. Fail loud rather than print "restored" over
  # a skipped volume.
  case "$_vol" in
  *[!A-Za-z0-9_.-]* | "" | .* | *..*)
    echo "error: refusing to restore '${_age}': volume names are [A-Za-z0-9_.-]" >&2
    exit 1
    ;;
  esac
  if ! age --decrypt --identity "$IDENTITY" \
    --output "${SCRATCH}/${_vol}.tar" "$_age"; then
    echo "error: age could not decrypt '$(basename "$_age")' — wrong identity, or a corrupt copy." >&2
    exit 1
  fi
  if ! check_members "${SCRATCH}/${_vol}.tar"; then
    exit 1
  fi
  # Cross-check the decrypted bytes against the hash the backup recorded:
  # a corrupt download that still decrypts fails here, not over live data.
  _want="$(grep -F "plaintext-sha256 ${_vol}.tar=" "${FROM_DIR}/MANIFEST" 2>/dev/null | sed 's/.*=//' | head -n 1 || true)"
  if [ -z "$_want" ]; then
    echo "error: MANIFEST has no plaintext hash for ${_vol}.tar — refusing an unanchored archive." >&2
    exit 1
  fi
  # shellcheck disable=SC2086
  _got="$($SUM "${SCRATCH}/${_vol}.tar" | cut -d' ' -f1)"
  if [ "$_got" != "$_want" ]; then
    echo "error: decrypted ${_vol}.tar does not match its MANIFEST hash — refusing a corrupt copy." >&2
    exit 1
  fi
  echo "    ${_vol}: decrypt + members + hash ok"
done

echo "==> stop the stack"
echo "    project ${PROJECT}"
# From here on the EXIT trap owns the restart: it runs even when a later
# step aborts the script under `set -e` or a signal ends it.
STOPPED=1
ce down --remove-orphans

for tar in "${SCRATCH}"/*.tar; do
  [ -f "$tar" ] || continue
  vol="$(basename "$tar" .tar)"
  # Validated above, re-checked here: only plain volume characters may
  # pass to the helper's `sh -c`, so a hostile filename cannot inject a
  # second command (or wipe an unrelated volume).
  case "$vol" in
  *[!A-Za-z0-9_.-]* | "" | .* | *..*)
    echo "error: refusing to restore '${tar}': volume names are [A-Za-z0-9_.-]" >&2
    exit 1
    ;;
  esac
  name="${PROJECT}_${vol}"
  echo "==> ${vol}"
  "$ENGINE" volume rm -f "$name" >/dev/null 2>&1 || true
  "$ENGINE" volume create "$name" >/dev/null
  "$ENGINE" run --rm --entrypoint sh \
    -v "${name}:/vol" \
    -v "${SCRATCH}:/in:ro" \
    "$HELPER" -c "tar -xf /in/${vol}.tar -C /vol"
done

# The restart, the scratch cleanup, and the success lines run in the EXIT
# trap above, after this last step: a tar or volume failure still restarts
# the stack and wipes scratch, and a failed run never prints "restored"
# over a dead edge.
