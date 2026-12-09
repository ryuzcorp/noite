#!/bin/sh
# Live sandbox-cell forensics for the engine-migration rehearsal.
#
# Runs in the background while e2e/specs/sandbox.spec.ts runs: every new
# `cello.cell` container gets a full inspect, an in-cell network check, the
# attached bridge state, and the runner's own gateway table, so a migrated
# stack's cell networking can be diffed against a fresh stack's at the moment
# the cells are alive (post-test captures see empty bridges and miss
# netavark's dynamic rules). Fleet (Cello) logs ride along, so the engine,
# fence, and bridge keep-or-create decisions land in the same file.
#
# Best effort throughout: nothing here may fail the rehearsal.
#
# usage: migrate-cell-forensics.sh OUT PROJECT NOITE_DIR API GRANT [CTX]
#   OUT       forensics log to append to
#   PROJECT   compose project name
#   NOITE_DIR install dir holding compose.yaml + overlays + .env
#   API       runner API base, e.g. http://localhost:18080
#   GRANT     bearer grant for /projects/e2e-sandbox/logs
#   CTX       optional `docker --context` for compose (fresh-stack leg)
set -u

OUT="$1"
PROJECT="$2"
NOITE_DIR="$3"
API="$4"
GRANT="$5"
CTX="${6:-}"

if [ -n "$CTX" ]; then
  # shellcheck disable=SC2086
  CE="sudo -n docker --context $CTX compose -p $PROJECT -f $NOITE_DIR/compose.yaml -f $NOITE_DIR/compose.multi.yaml -f $NOITE_DIR/compose.tunnel.yaml"
else
  # shellcheck disable=SC2086
  CE="sudo -n docker compose -p $PROJECT -f $NOITE_DIR/compose.yaml -f $NOITE_DIR/compose.multi.yaml -f $NOITE_DIR/compose.tunnel.yaml"
fi

note() {
  printf '%s %s\n' "$(date -u +%FT%TZ)" "$*" >>"$OUT" 2>/dev/null || true
}

# One fleet-logs fetch, appended only when the body moved (the ring
# accumulates; the poller would otherwise copy it every round).
LAST_LOGS_HASH=""
fleet_logs() {
  _body="$(curl -sS -m 20 -H "Authorization: Bearer $GRANT" \
    "$API/projects/e2e-sandbox/logs?since=3h&limit=1000" 2>/dev/null)" || return 0
  [ -n "$_body" ] || return 0
  _hash="$(printf '%s' "$_body" | sha256sum 2>/dev/null | cut -d' ' -f1)"
  [ -n "$_hash" ] || return 0
  if [ "$_hash" != "$LAST_LOGS_HASH" ]; then
    LAST_LOGS_HASH="$_hash"
    {
      echo "=== fleet logs (e2e-sandbox) ==="
      printf '%s\n' "$_body" | tail -c 20000
    } >>"$OUT" 2>&1 || true
  fi
  return 0
}

note "=== cell forensics start (project $PROJECT) ==="
{
  echo "=== baseline: podman networks ==="
  sudo -n podman network ls 2>&1
  echo "=== baseline: runner gateway table ==="
  # shellcheck disable=SC2086
  $CE exec -T noite nft list table inet noite_gateway 2>&1
  echo "=== baseline: relay volume ==="
  # shellcheck disable=SC2086
  $CE exec -T noite ls -lan /data/sandbox-relay 2>&1
} >>"$OUT" 2>&1 || true

SEEN=""
RELAY_DONE=""
END_AT=$(( $(date +%s) + 1800 ))
while [ "$(date +%s)" -lt "$END_AT" ]; do
  CELLS="$(sudo -n podman ps --format '{{.Names}}' --filter 'label=cello.cell' 2>/dev/null)" || CELLS=""
  for c in $CELLS; do
    case " $SEEN " in
      *" $c "*) continue ;;
    esac
    SEEN="$SEEN $c"
    note "=== new cell: $c ==="
    {
      echo "=== podman inspect $c ==="
      sudo -n podman inspect "$c" 2>&1
      echo "=== podman exec $c (netns: routes/arp/dns) ==="
      sudo -n podman exec "$c" sh -c 'cat /proc/net/route; echo ---; cat /proc/net/arp; echo ---; cat /etc/resolv.conf' 2>&1
      sudo -n podman exec "$c" sh -c 'command -v node >/dev/null && node -e "require(\"dns\").lookup(\"example.com\",(e,a)=>console.log(e?(\"DNS-ERR:\"+e.message):(\"DNS-OK:\"+a))" || echo no-node' 2>&1
      echo "=== host bridge addrs (stale Docker cello0/cello1 shadow 10.89.x?) ==="
      for _br in cello0 cello1; do echo "--- $_br ---"; sudo -n ip addr show dev "$_br" 2>&1; done
      echo "=== host bridge links ==="
      sudo -n bridge link show 2>&1 | head -30 || true
      echo "=== host nft (test-time dynamic rules + DOCKER counters) ==="
      sudo -n nft list ruleset 2>&1 | head -250 || true
      echo "=== runner gateway table ==="
      # shellcheck disable=SC2086
      $CE exec -T noite nft list table inet noite_gateway 2>&1
      echo "=== runner routes ==="
      # shellcheck disable=SC2086
      $CE exec -T noite sh -c 'ip route 2>/dev/null || cat /proc/net/route' 2>&1
    } >>"$OUT" 2>&1 || true
    if [ -z "$RELAY_DONE" ]; then
      RELAY_DONE=1
      {
        echo "=== relay containers ==="
        sudo -n podman ps -a --filter 'label=noite.relay' --format 'table {{.Names}}\t{{.Image}}\t{{.Status}}' 2>&1
        for r in $(sudo -n podman ps --format '{{.Names}}' --filter 'label=noite.relay' 2>/dev/null); do
          echo "=== relay inspect $r (Networks) ==="
          sudo -n podman inspect "$r" --format '{{json .NetworkSettings.Networks}}' 2>&1
        done
      } >>"$OUT" 2>&1 || true
    fi
    fleet_logs
  done
  sleep 5
done
note "=== cell forensics deadline reached ==="
fleet_logs
