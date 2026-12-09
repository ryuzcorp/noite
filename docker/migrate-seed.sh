#!/bin/sh
# Seed and verify the engine-migration rehearsal (and only the rehearsal —
# never run this against prod: it deploys a probe app and writes tenant
# data). Two modes over the same probe:
#
#   SEED_API=http://localhost:18080 SEED_RUNNER_TOKEN=... SEED_GRANT=... \
#     sh docker/migrate-seed.sh seed    # deploy probe app, write D1 row + R2 object
#   SEED_API=... SEED_RUNNER_TOKEN=... sh docker/migrate-seed.sh verify
#                                       # re-read everything, fail on drift
#
# Env:
#   SEED_API           runner API base (default http://localhost:8080)
#   SEED_RUNNER_TOKEN  operator token for /v1/* (required)
#   SEED_GRANT         scoped grant, the git-push credential (seed only)
#   SEED_SLUG          probe app slug (default migrate-probe)
#   SEED_FIXTURE       sample app dir (default e2e/test next to this script)
#   SEED_OUT           where seed writes its expectations
#                      (default /tmp/migrate-seed.json)
#   SEED_TIMEOUT_S     per-wait budget in seconds (default 300)
set -eu

SEED_API="${SEED_API:-http://localhost:8080}"
SEED_SLUG="${SEED_SLUG:-migrate-probe}"
SEED_OUT="${SEED_OUT:-/tmp/migrate-seed.json}"
SEED_TIMEOUT_S="${SEED_TIMEOUT_S:-300}"
SCRIPT_DIR="$(CDPATH= cd -- "$(dirname "$0")" && pwd)"
SEED_FIXTURE="${SEED_FIXTURE:-$SCRIPT_DIR/../e2e/test}"
# The python snippets below read these from the environment, and a
# `VAR=x cmd1 | cmd2` prefix only reaches cmd1 — so export them instead.
export SEED_API SEED_SLUG SEED_OUT SEED_TIMEOUT_S SEED_FIXTURE

MODE="${1:-seed}"
[ -n "${SEED_RUNNER_TOKEN:-}" ] || {
  echo "error: SEED_RUNNER_TOKEN is required" >&2
  exit 2
}

api() {
  # api METHOD PATH [DATA] -> prints body; fails on transport error.
  _m="$1"
  _p="$2"
  _d="${3:-}"
  if [ -n "$_d" ]; then
    curl -sS -m 20 -X "$_m" -H "Authorization: Bearer $SEED_RUNNER_TOKEN" \
      -H 'content-type: application/json' --data "$_d" "$SEED_API$_p"
  else
    curl -sS -m 20 -X "$_m" -H "Authorization: Bearer $SEED_RUNNER_TOKEN" "$SEED_API$_p"
  fi
}

api_code() {
  # api_code METHOD PATH [DATA] -> prints the HTTP status only.
  _m="$1"
  _p="$2"
  _d="${3:-}"
  if [ -n "$_d" ]; then
    curl -sS -m 20 -o /dev/null -w '%{http_code}' -X "$_m" \
      -H "Authorization: Bearer $SEED_RUNNER_TOKEN" -H 'content-type: application/json' \
      --data "$_d" "$SEED_API$_p"
  else
    curl -sS -m 20 -o /dev/null -w '%{http_code}' -X "$_m" \
      -H "Authorization: Bearer $SEED_RUNNER_TOKEN" "$SEED_API$_p"
  fi
}

app_id() {
  api GET /v1/apps | python3 -c '
import json, os, sys
for a in json.load(sys.stdin):
    if isinstance(a, dict) and a.get("slug") == os.environ["SEED_SLUG"]:
        print(a["id"])
        break
'
}

app_port() {
  api GET /v1/apps 2>/dev/null | python3 -c '
import json, os, sys
for a in json.load(sys.stdin):
    if isinstance(a, dict) and a.get("slug") == os.environ["SEED_SLUG"] and a.get("listenPort"):
        print(a["listenPort"])
        break
' 2>/dev/null
}

d1_probe_count() {
  # d1_probe_count APP_ID -> filtered `total` for the probe note, exactly
  # the storage.spec referee: POST with the search body (a bare GET has no
  # Json body and never answers rows), and the deploy seeds its own row, so
  # only the marker search proves this seed's write.
  api POST "/v1/apps/$1/storage/d1/demo/tables/migration_probe/rows" '{"filters":[],"page":0,"pageSize":25,"search":"migrate-probe-row","sort":null}' 2>/dev/null | python3 -c '
import json, sys
try:
    print(json.load(sys.stdin).get("total", 0))
except Exception:
    print(0)
' 2>/dev/null
}

seed_git_push() {
  # Push the fixture; prints the pushed SHA (the deploy row to wait for).
  [ -n "${SEED_GRANT:-}" ] || {
    echo "error: SEED_GRANT is required for seed" >&2
    exit 2
  }
  _dir="$(mktemp -d "${TMPDIR:-/tmp}/migrate-seed-XXXXXX")"
  cp -r "$SEED_FIXTURE/." "$_dir/"
  rm -rf "$_dir/.git"
  _host="$(printf '%s' "$SEED_API" | sed 's|^https\?://||')"
  (
    cd "$_dir" &&
      git init -b main -q &&
      git -c user.email="migrate@noite.local" -c user.name="migrate" add -A &&
      git -c user.email="migrate@noite.local" -c user.name="migrate" commit -qm "migrate probe" &&
      git remote add origin "http://git:${SEED_GRANT}@${_host}/v1/git/${SEED_SLUG}" &&
      git push -qf origin main &&
      git rev-parse HEAD
  )
  _rc=$?
  rm -rf "$_dir"
  return $_rc
}

wait_deploy() {
  # wait_deploy APP_ID [SHA] -> 0 once the tip deploy row is terminal and
  # successful (mirrors helpers.waitForDeploy: success|failed|cancelled|
  # stalled; a write during activation can land in a superseded generation).
  _wd_id="$1"
  # Exported, not prefixed: a `VAR=x` prefix on the left side of a pipeline
  # never reaches the right side's python.
  SEED_WD_SHA="${2:-}"
  export SEED_WD_SHA
  _wait=0
  while [ "$_wait" -lt "$SEED_TIMEOUT_S" ]; do
    _wd_status="$(api GET "/v1/apps/$_wd_id/deploys" 2>/dev/null | python3 -c '
import json, os, sys
try:
    deploys = json.load(sys.stdin)
except Exception:
    print("no-row")
    raise SystemExit
latest = deploys[0] if deploys else {}
status = latest.get("status", "no-row")
want = os.environ.get("SEED_WD_SHA") or ""
if want and latest.get("sha") != want:
    print("waiting:" + status)
elif status in ("success", "failed", "cancelled", "stalled"):
    print(status)
else:
    print("waiting:" + status)
' 2>/dev/null || echo no-row)"
    case "$_wd_status" in
    success) return 0 ;;
    failed | cancelled | stalled)
      echo "error: deploy ended ${_wd_status}" >&2
      return 1
      ;;
    esac
    sleep 5
    _wait=$((_wait + 5))
  done
  echo "error: deploy never reached terminal state" >&2
  return 1
}

wait_tenant() {
  # wait_tenant -> prints the serving port; fails after SEED_TIMEOUT_S.
  _wait=0
  while [ "$_wait" -lt "$SEED_TIMEOUT_S" ]; do
    _port="$(app_port || true)"
    if [ -n "$_port" ] && curl -sS -m 5 -o /dev/null "http://localhost:${_port}/?read=1" 2>/dev/null; then
      printf '%s\n' "$_port"
      return 0
    fi
    sleep 5
    _wait=$((_wait + 5))
  done
  echo "error: tenant never served" >&2
  return 1
}

cmd_seed() {
  echo "==> seed: create app ${SEED_SLUG}"
  _id="$(app_id || true)"
  if [ -z "$_id" ]; then
    _code="$(api_code POST /v1/apps "{\"name\":\"$SEED_SLUG\",\"slug\":\"$SEED_SLUG\"}")"
    case "$_code" in
    200 | 201) ;;
    *)
      echo "error: POST /v1/apps answered ${_code}" >&2
      exit 1
      ;;
    esac
    _id="$(app_id)"
    [ -n "$_id" ] || {
      echo "error: app ${SEED_SLUG} was not created" >&2
      exit 1
    }
  fi
  echo "    app id ${_id}"

  echo "==> seed: push fixture"
  _sha="$(seed_git_push)"
  echo "    pushed ${_sha}"

  echo "==> seed: wait for the deploy to settle"
  wait_deploy "$_id" "$_sha"
  echo "    tip: $(api GET "/v1/apps/$_id/deploys" 2>/dev/null)"

  echo "==> seed: wait for the tenant to serve"
  _port="$(wait_tenant)"
  echo "    tenant on :${_port}"
  _n="$(curl -sS -m 10 "http://localhost:${_port}/?read=1" | python3 -c 'import json,sys; print(json.load(sys.stdin)["n"])')"
  echo "    counter n=${_n}"

  echo "==> seed: D1 row"
  _code="$(api_code POST "/v1/apps/$_id/storage/d1/demo/write" '{"op":"insert","table":"migration_probe","values":{"id":"4242","note":"migrate-probe-row"}}')"
  [ "$_code" = 200 ] || {
    echo "error: D1 write answered ${_code}" >&2
    exit 1
  }
  # One-shot diagnostics (rehearsal only): the tables inventory, the schema
  # the write targeted, and the first rows read. No secrets in these bodies.
  echo "    inventory: $(api GET "/v1/apps/$_id/storage" 2>/dev/null)"
  echo "    schema: $(api GET "/v1/apps/$_id/storage/d1/demo/tables/migration_probe/schema" 2>/dev/null)"
  echo "    rows: $(api GET "/v1/apps/$_id/storage/d1/demo/tables/migration_probe/rows" 2>/dev/null)"
  _wait=0
  while [ "$_wait" -lt "$SEED_TIMEOUT_S" ]; do
    if [ "$(d1_probe_count "$_id" || echo 0)" = 1 ]; then
      break
    fi
    sleep 5
    _wait=$((_wait + 5))
  done
  [ "$(d1_probe_count "$_id")" = 1 ] || {
    echo "error: D1 probe row never landed" >&2
    exit 1
  }

  echo "==> seed: R2 object"
  _code="$(curl -sS -m 20 -o /dev/null -w '%{http_code}' -X PUT \
    -H "Authorization: Bearer $SEED_RUNNER_TOKEN" -H 'content-type: text/plain' \
    --data 'noite migration probe' \
    "$SEED_API/v1/apps/$_id/storage/r2/uploads/object?key=migrate-probe.txt")"
  [ "$_code" = 200 ] || {
    echo "error: R2 put answered ${_code}" >&2
    exit 1
  }
  _r2="$(curl -sS -m 10 "http://localhost:${_port}/files/migrate-probe.txt")"
  [ "$_r2" = "noite migration probe" ] || {
    echo "error: Worker did not read back the R2 object" >&2
    exit 1
  }

  SEED_ID="$_id" SEED_PORT="$_port" SEED_N="$_n" python3 -c '
import json, os
json.dump({"appId": os.environ["SEED_ID"], "port": int(os.environ["SEED_PORT"]),
           "n": int(os.environ["SEED_N"]), "r2": "noite migration probe"},
          open(os.environ["SEED_OUT"], "w"), indent=2)
'
  echo "seed ok: app ${_id} port ${_port} n=${_n} (expectations in ${SEED_OUT})"
}

cmd_verify() {
  [ -f "$SEED_OUT" ] || {
    echo "error: no ${SEED_OUT} — run seed first" >&2
    exit 2
  }
  _id="$(python3 -c 'import json,os; print(json.load(open(os.environ["SEED_OUT"]))["appId"])')"
  _want_n="$(python3 -c 'import json,os; print(json.load(open(os.environ["SEED_OUT"]))["n"])')"
  _want_r2="$(python3 -c 'import json,os; print(json.load(open(os.environ["SEED_OUT"]))["r2"])')"
  echo "==> verify: app ${_id}"

  _port="$(app_port || true)"
  [ -n "$_port" ] || {
    echo "error: probe app has no listenPort after the move" >&2
    exit 1
  }
  echo "    tenant on :${_port}"
  _n="$(curl -sS -m 10 "http://localhost:${_port}/?read=1" | python3 -c 'import json,sys; print(json.load(sys.stdin)["n"])')"
  [ "$_n" = "$_want_n" ] || {
    echo "error: counter drifted: ${_n} != ${_want_n}" >&2
    exit 1
  }
  echo "    counter n=${_n} (unchanged)"

  [ "$(d1_probe_count "$_id")" = 1 ] || {
    echo "error: D1 probe row is not exactly 1 after the move" >&2
    exit 1
  }
  echo "    D1 row present"

  _r2="$(curl -sS -m 10 "http://localhost:${_port}/files/migrate-probe.txt")"
  [ "$_r2" = "$_want_r2" ] || {
    echo "error: R2 object drifted" >&2
    exit 1
  }
  echo "    R2 object intact"
  echo "verify ok"
}

case "$MODE" in
seed) cmd_seed ;;
verify) cmd_verify ;;
*)
  echo "usage: SEED_RUNNER_TOKEN=... [SEED_GRANT=...] sh docker/migrate-seed.sh seed|verify" >&2
  exit 2
  ;;
esac
